//! Slice segment header (7.3.6.1) parsing.
use crate::bits::BitReader;
use crate::nal::{unescape_prefix, NalHeader};
use crate::params::ParamSets;
use crate::pps::Pps;
use crate::rps::{parse_st_rps, StRps};
use crate::sps::Sps;
use crate::util::{ceil_log2, rd, wr};
use crate::{Error, Result};

/// Maximum `num_entry_point_offsets` accepted.
pub const MAX_ENTRY_POINTS: usize = 4096;
/// Maximum long-term entries (SPS candidates + explicit) per slice.
pub const MAX_LT: usize = 16;

/// slice_type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SliceType {
    /// B slice (0).
    B,
    /// P slice (1).
    P,
    /// I slice (2).
    #[default]
    I,
}

/// One long-term reference picture entry of the slice header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LtEntry {
    /// PocLsbLt.
    pub poc_lsb: u32,
    /// UsedByCurrPicLt.
    pub used_by_curr: bool,
    /// delta_poc_msb_present_flag.
    pub msb_present: bool,
    /// DeltaPocMsbCycleLt (accumulated).
    pub delta_msb_cycle: u32,
    /// lt_idx_sps when taken from the SPS candidates, else -1.
    pub lt_idx_sps: i8,
}

/// Explicit weighted prediction parameters with derived values.
/// Index `[list][ref_idx]`; chroma `[list][ref_idx][cb/cr]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PredWeightTable {
    /// luma_log2_weight_denom.
    pub luma_log2_denom: u8,
    /// ChromaLog2WeightDenom.
    pub chroma_log2_denom: u8,
    /// LumaWeightLX.
    pub luma_weight: [[i16; 16]; 2],
    /// luma_offset_lX.
    pub luma_offset: [[i16; 16]; 2],
    /// ChromaWeightLX.
    pub chroma_weight: [[[i16; 2]; 16]; 2],
    /// ChromaOffsetLX.
    pub chroma_offset: [[[i16; 2]; 16]; 2],
}

/// A parsed slice segment header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SliceHeader {
    /// NAL unit type of the slice.
    pub nal_type: u8,
    /// TemporalId.
    pub temporal_id: u8,
    /// first_slice_segment_in_pic_flag.
    pub first_slice_segment_in_pic: bool,
    /// no_output_of_prior_pics_flag.
    pub no_output_of_prior_pics: bool,
    /// slice_pic_parameter_set_id.
    pub pps_id: u8,
    /// dependent_slice_segment_flag.
    pub dependent_slice_segment: bool,
    /// slice_segment_address.
    pub slice_segment_address: u32,
    /// slice_type.
    pub slice_type: SliceType,
    /// pic_output_flag (true when absent).
    pub pic_output_flag: bool,
    /// colour_plane_id.
    pub colour_plane_id: u8,
    /// slice_pic_order_cnt_lsb (0 for IDR).
    pub poc_lsb: u32,
    /// short_term_ref_pic_set_sps_flag.
    pub st_rps_sps_flag: bool,
    /// short_term_ref_pic_set_idx.
    pub st_rps_idx: u8,
    /// The resolved short-term RPS (empty for IDR).
    pub st_rps: StRps,
    /// Number of valid `lt` entries.
    pub num_lt: u8,
    /// num_long_term_sps (the first entries of `lt`).
    pub num_long_term_sps: u8,
    /// Long-term entries.
    pub lt: [LtEntry; MAX_LT],
    /// slice_temporal_mvp_enabled_flag.
    pub temporal_mvp_enabled: bool,
    /// slice_sao_luma_flag.
    pub sao_luma: bool,
    /// slice_sao_chroma_flag.
    pub sao_chroma: bool,
    /// num_ref_idx_lX_active_minus1 + 1 (0 for unused lists).
    pub num_ref_idx_active: [u8; 2],
    /// ref_pic_list_modification_flag_lX.
    pub rpl_modification_flag: [bool; 2],
    /// list_entry_lX.
    pub list_entry: [[u8; 16]; 2],
    /// mvd_l1_zero_flag.
    pub mvd_l1_zero: bool,
    /// cabac_init_flag.
    pub cabac_init: bool,
    /// collocated_from_l0_flag.
    pub collocated_from_l0: bool,
    /// collocated_ref_idx.
    pub collocated_ref_idx: u8,
    /// Weighted prediction table, when present.
    pub pred_weight: Option<PredWeightTable>,
    /// MaxNumMergeCand.
    pub max_num_merge_cand: u8,
    /// slice_qp_delta.
    pub qp_delta: i32,
    /// SliceQpY.
    pub slice_qp: i32,
    /// slice_cb_qp_offset.
    pub cb_qp_offset: i32,
    /// slice_cr_qp_offset.
    pub cr_qp_offset: i32,
    /// cu_chroma_qp_offset_enabled_flag.
    pub cu_chroma_qp_offset_enabled: bool,
    /// slice_deblocking_filter_disabled_flag (effective).
    pub deblocking_filter_disabled: bool,
    /// slice_beta_offset_div2 (effective).
    pub beta_offset_div2: i8,
    /// slice_tc_offset_div2 (effective).
    pub tc_offset_div2: i8,
    /// slice_loop_filter_across_slices_enabled_flag (effective).
    pub loop_filter_across_slices: bool,
    /// num_entry_point_offsets.
    pub num_entry_points: u32,
    /// offset_len_minus1 + 1.
    pub entry_offset_len: u8,
    /// NumPicTotalCurr.
    pub num_pic_total_curr: u8,
    /// Byte offset of the slice segment data inside the RBSP (after the 2-byte NAL header).
    pub data_offset: usize,
}

impl SliceHeader {
    /// IRAP NAL type.
    pub fn is_irap(&self) -> bool {
        (16..=23).contains(&self.nal_type)
    }
    /// True for P or B slices.
    pub fn is_inter(&self) -> bool {
        self.slice_type != SliceType::I
    }
    /// Number of reference lists used (0, 1 or 2).
    pub fn num_lists(&self) -> usize {
        match self.slice_type {
            SliceType::I => 0,
            SliceType::P => 1,
            SliceType::B => 2,
        }
    }
}

impl SliceHeader {
    /// A header with default (all zero / inferred) values for `nal`; mainly for tests and
    /// callers that build headers by hand.
    pub fn new(nal: NalHeader) -> SliceHeader {
        blank(nal)
    }
}

fn blank(nal: NalHeader) -> SliceHeader {
    SliceHeader {
        nal_type: nal.nal_type,
        temporal_id: nal.temporal_id,
        first_slice_segment_in_pic: false,
        no_output_of_prior_pics: false,
        pps_id: 0,
        dependent_slice_segment: false,
        slice_segment_address: 0,
        slice_type: SliceType::I,
        pic_output_flag: true,
        colour_plane_id: 0,
        poc_lsb: 0,
        st_rps_sps_flag: false,
        st_rps_idx: 0,
        st_rps: StRps::default(),
        num_lt: 0,
        num_long_term_sps: 0,
        lt: [LtEntry::default(); MAX_LT],
        temporal_mvp_enabled: false,
        sao_luma: false,
        sao_chroma: false,
        num_ref_idx_active: [0, 0],
        rpl_modification_flag: [false; 2],
        list_entry: [[0; 16]; 2],
        mvd_l1_zero: false,
        cabac_init: false,
        collocated_from_l0: true,
        collocated_ref_idx: 0,
        pred_weight: None,
        max_num_merge_cand: 5,
        qp_delta: 0,
        slice_qp: 0,
        cb_qp_offset: 0,
        cr_qp_offset: 0,
        cu_chroma_qp_offset_enabled: false,
        deblocking_filter_disabled: false,
        beta_offset_div2: 0,
        tc_offset_div2: 0,
        loop_filter_across_slices: false,
        num_entry_points: 0,
        entry_offset_len: 0,
        num_pic_total_curr: 0,
        data_offset: 0,
    }
}

fn parse_pred_weight(
    r: &mut BitReader<'_>,
    sps: &Sps,
    nref: [u8; 2],
    is_b: bool,
) -> Result<PredWeightTable> {
    let luma_denom = r.ue_max(7)? as u8;
    let chroma = sps.chroma_array_type != 0;
    let chroma_denom = if chroma {
        let v = i32::from(luma_denom) + r.se()?;
        if !(0..=7).contains(&v) {
            return Err(Error::Invalid);
        }
        v as u8
    } else {
        0
    };
    let hp = sps.range_ext.high_precision_offsets;
    let half_y: i32 = if hp {
        1 << (sps.bit_depth_luma - 1)
    } else {
        128
    };
    let half_c: i32 = if hp {
        1 << (sps.bit_depth_chroma - 1)
    } else {
        128
    };
    let mut t = PredWeightTable {
        luma_log2_denom: luma_denom,
        chroma_log2_denom: chroma_denom,
        luma_weight: [[1 << luma_denom; 16]; 2],
        luma_offset: [[0; 16]; 2],
        chroma_weight: [[[1 << chroma_denom; 2]; 16]; 2],
        chroma_offset: [[[0; 2]; 16]; 2],
    };
    let lists = if is_b { 2 } else { 1 };
    for l in 0..lists {
        let n = usize::from(rd(&nref, l));
        let mut lf = [false; 16];
        let mut cf = [false; 16];
        for i in 0..n {
            wr(&mut lf, i, r.flag()?);
        }
        if chroma {
            for i in 0..n {
                wr(&mut cf, i, r.flag()?);
            }
        }
        for i in 0..n {
            if rd(&lf, i) {
                let dw = r.se_range(-128, 127)?;
                let off = r.se_range(-half_y, half_y - 1)?;
                if let Some(a) = t.luma_weight.get_mut(l) {
                    wr(a, i, ((1i32 << luma_denom) + dw) as i16);
                }
                if let Some(a) = t.luma_offset.get_mut(l) {
                    wr(a, i, off as i16);
                }
            }
            if rd(&cf, i) {
                for j in 0..2usize {
                    let dw = r.se_range(-128, 127)?;
                    let doff = r.se_range(-4 * half_c, 4 * half_c - 1)?;
                    let w = (1i32 << chroma_denom) + dw;
                    let o =
                        (half_c + doff - ((half_c * w) >> chroma_denom)).clamp(-half_c, half_c - 1);
                    if let Some(a) = t.chroma_weight.get_mut(l).and_then(|a| a.get_mut(i)) {
                        wr(a, j, w as i16);
                    }
                    if let Some(a) = t.chroma_offset.get_mut(l).and_then(|a| a.get_mut(i)) {
                        wr(a, j, o as i16);
                    }
                }
            }
        }
    }
    Ok(t)
}

/// Parse a slice segment header from an RBSP (emulation prevention removed, NAL
/// header already stripped). `prev` is the previous independent slice segment
/// header of the same picture, required for dependent slice segments.
/// Entry point offsets (each `offset_minus1 + 1`, in escaped bytes) are written to
/// `entries` when given; `Error::BufferTooSmall` if it is too short.
pub fn parse_slice_rbsp(
    ps: &ParamSets,
    nal: NalHeader,
    rbsp: &[u8],
    prev: Option<&SliceHeader>,
    mut entries: Option<&mut [u32]>,
) -> Result<SliceHeader> {
    if !nal.is_vcl() || nal.nal_type > 21 || (10..=15).contains(&nal.nal_type) {
        return Err(Error::Unsupported);
    }
    let mut r = BitReader::new(rbsp);
    let first = r.flag()?;
    let mut no_output_of_prior = false;
    if nal.is_irap() {
        no_output_of_prior = r.flag()?;
    }
    let pps_id = r.ue_max(63)? as u8;
    let pps: &Pps = ps.pps(pps_id).ok_or(Error::MissingParamSet)?;
    let sps: &Sps = ps.sps(pps.sps_id).ok_or(Error::MissingParamSet)?;
    pps.validate_with(sps)?;
    let mut dependent = false;
    let mut address = 0u32;
    if !first {
        if pps.dependent_slice_segments_enabled {
            dependent = r.flag()?;
        }
        let n = sps.pic_size_in_ctbs();
        address = r.u(ceil_log2(n))?;
        if address >= n {
            return Err(Error::Invalid);
        }
    }
    let mut h;
    if dependent {
        let p = prev.ok_or(Error::NotDecodable)?;
        h = *p;
        h.nal_type = nal.nal_type;
        h.temporal_id = nal.temporal_id;
    } else {
        h = blank(nal);
        let n_extra = u32::from(pps.num_extra_slice_header_bits);
        r.skip(n_extra as usize)?;
        let st = r.ue_max(2)?;
        h.slice_type = match st {
            0 => SliceType::B,
            1 => SliceType::P,
            _ => SliceType::I,
        };
        if nal.is_irap() && h.slice_type != SliceType::I {
            return Err(Error::Invalid);
        }
        if pps.output_flag_present {
            h.pic_output_flag = r.flag()?;
        }
        if sps.separate_colour_plane {
            h.colour_plane_id = r.u(2)? as u8;
        }
        if !nal.is_idr() {
            h.poc_lsb = r.u(u32::from(sps.log2_max_poc_lsb))?;
            h.st_rps_sps_flag = r.flag()?;
            let nsets = usize::from(sps.num_st_rps);
            if !h.st_rps_sps_flag {
                h.st_rps =
                    parse_st_rps(&mut r, nsets, nsets, sps.st_rps.get(..nsets).unwrap_or(&[]))?;
            } else {
                if nsets == 0 {
                    return Err(Error::Invalid);
                }
                let idx = if nsets > 1 {
                    r.u(ceil_log2(nsets as u32))? as usize
                } else {
                    0
                };
                h.st_rps_idx = idx as u8;
                h.st_rps = *sps.st_rps_at(idx).ok_or(Error::Invalid)?;
            }
            if sps.long_term_ref_pics_present {
                let nsps_cand = u32::from(sps.num_long_term_ref_pics_sps);
                let num_lt_sps = if nsps_cand > 0 {
                    r.ue_max(nsps_cand)?
                } else {
                    0
                };
                let num_lt_pics = r.ue_max(MAX_LT as u32)?;
                let total = num_lt_sps + num_lt_pics;
                if total as usize > MAX_LT {
                    return Err(Error::Invalid);
                }
                h.num_long_term_sps = num_lt_sps as u8;
                h.num_lt = total as u8;
                let mut prev_cycle = 0u32;
                for i in 0..total as usize {
                    let mut e = LtEntry {
                        lt_idx_sps: -1,
                        ..LtEntry::default()
                    };
                    if (i as u32) < num_lt_sps {
                        let idx = if nsps_cand > 1 {
                            r.u(ceil_log2(nsps_cand))?
                        } else {
                            0
                        };
                        if idx >= nsps_cand {
                            return Err(Error::Invalid);
                        }
                        e.poc_lsb = u32::from(rd(&sps.lt_ref_pic_poc_lsb_sps, idx as usize));
                        e.used_by_curr = (sps.used_by_curr_pic_lt_sps >> idx) & 1 == 1;
                        e.lt_idx_sps = idx as i8;
                    } else {
                        e.poc_lsb = r.u(u32::from(sps.log2_max_poc_lsb))?;
                        e.used_by_curr = r.flag()?;
                    }
                    e.msb_present = r.flag()?;
                    let mut cycle = 0u32;
                    if e.msb_present {
                        cycle = r.ue_max(1 << 16)?;
                    }
                    if i != 0 && i as u32 != num_lt_sps {
                        cycle += prev_cycle;
                    }
                    if cycle > (1 << 20) {
                        return Err(Error::Invalid);
                    }
                    prev_cycle = cycle;
                    e.delta_msb_cycle = cycle;
                    wr(&mut h.lt, i, e);
                }
            }
            if sps.temporal_mvp_enabled {
                h.temporal_mvp_enabled = r.flag()?;
            }
        }
        let mut total_curr = h.st_rps.num_used();
        for i in 0..usize::from(h.num_lt) {
            if rd(&h.lt, i).used_by_curr {
                total_curr += 1;
            }
        }
        h.num_pic_total_curr = total_curr.min(255) as u8;
        if sps.sao_enabled {
            h.sao_luma = r.flag()?;
            if sps.chroma_array_type != 0 {
                h.sao_chroma = r.flag()?;
            }
        }
        if h.is_inter() {
            let is_b = h.slice_type == SliceType::B;
            h.num_ref_idx_active = [
                rd(&pps.num_ref_idx_default_active, 0),
                if is_b {
                    rd(&pps.num_ref_idx_default_active, 1)
                } else {
                    0
                },
            ];
            if r.flag()? {
                h.num_ref_idx_active[0] = r.ue_max(14)? as u8 + 1;
                if is_b {
                    h.num_ref_idx_active[1] = r.ue_max(14)? as u8 + 1;
                }
            }
            if pps.lists_modification_present && h.num_pic_total_curr > 1 {
                let bits = ceil_log2(u32::from(h.num_pic_total_curr));
                for l in 0..h.num_lists() {
                    let f = r.flag()?;
                    wr(&mut h.rpl_modification_flag, l, f);
                    if f {
                        for i in 0..usize::from(rd(&h.num_ref_idx_active, l)) {
                            let e = r.u(bits)?;
                            if e >= u32::from(h.num_pic_total_curr) {
                                return Err(Error::Invalid);
                            }
                            if let Some(a) = h.list_entry.get_mut(l) {
                                wr(a, i, e as u8);
                            }
                        }
                    }
                }
            }
            if is_b {
                h.mvd_l1_zero = r.flag()?;
            }
            if pps.cabac_init_present {
                h.cabac_init = r.flag()?;
            }
            if h.temporal_mvp_enabled {
                if is_b {
                    h.collocated_from_l0 = r.flag()?;
                }
                let l = usize::from(!h.collocated_from_l0);
                let n = rd(&h.num_ref_idx_active, l);
                if n > 1 {
                    h.collocated_ref_idx = r.ue_max(u32::from(n) - 1)? as u8;
                }
            }
            if (pps.weighted_pred && h.slice_type == SliceType::P) || (pps.weighted_bipred && is_b)
            {
                h.pred_weight = Some(parse_pred_weight(&mut r, sps, h.num_ref_idx_active, is_b)?);
            }
            h.max_num_merge_cand = 5 - r.ue_max(4)? as u8;
        }
        h.qp_delta = r.se()?;
        h.slice_qp = 26 + pps.init_qp_minus26 + h.qp_delta;
        if h.slice_qp < -sps.qp_bd_offset_y() || h.slice_qp > 51 {
            return Err(Error::Invalid);
        }
        if pps.slice_chroma_qp_offsets_present {
            h.cb_qp_offset = r.se_range(-12, 12)?;
            h.cr_qp_offset = r.se_range(-12, 12)?;
        }
        if pps.range_ext.chroma_qp_offset_list_enabled {
            h.cu_chroma_qp_offset_enabled = r.flag()?;
        }
        let mut override_flag = false;
        if pps.deblocking_filter_override_enabled {
            override_flag = r.flag()?;
        }
        h.deblocking_filter_disabled = pps.deblocking_filter_disabled;
        h.beta_offset_div2 = pps.beta_offset_div2;
        h.tc_offset_div2 = pps.tc_offset_div2;
        if override_flag {
            h.deblocking_filter_disabled = r.flag()?;
            if !h.deblocking_filter_disabled {
                h.beta_offset_div2 = r.se_range(-6, 6)? as i8;
                h.tc_offset_div2 = r.se_range(-6, 6)? as i8;
            }
        }
        h.loop_filter_across_slices = pps.loop_filter_across_slices;
        if pps.loop_filter_across_slices
            && (h.sao_luma || h.sao_chroma || !h.deblocking_filter_disabled)
        {
            h.loop_filter_across_slices = r.flag()?;
        }
    }
    h.first_slice_segment_in_pic = first;
    h.no_output_of_prior_pics = no_output_of_prior;
    h.pps_id = pps_id;
    h.dependent_slice_segment = dependent;
    h.slice_segment_address = address;
    h.num_entry_points = 0;
    h.entry_offset_len = 0;
    if pps.tiles_enabled || pps.entropy_coding_sync_enabled {
        let n = r.ue_max(MAX_ENTRY_POINTS as u32)?;
        h.num_entry_points = n;
        if n > 0 {
            let len = r.ue_max(31)? + 1;
            h.entry_offset_len = len as u8;
            if let Some(e) = entries.as_deref() {
                if e.len() < n as usize {
                    return Err(Error::BufferTooSmall);
                }
            }
            for i in 0..n as usize {
                let v = r.u(len)?;
                let v = v.checked_add(1).ok_or(Error::Invalid)?;
                if let Some(e) = entries.as_deref_mut() {
                    wr(e, i, v);
                }
            }
        }
    }
    if pps.slice_segment_header_extension_present {
        let n = r.ue_max(256)?;
        r.skip(n as usize * 8)?;
    }
    r.byte_alignment()?;
    h.data_offset = r.byte_pos();
    Ok(h)
}

/// Parse a slice segment header from a complete NAL unit (with its 2-byte header).
/// `scratch` receives the unescaped prefix of the NAL and must be large enough for
/// the header (64 KiB is always enough; the NAL itself may be longer).
pub fn parse_slice(
    ps: &ParamSets,
    nal: &[u8],
    scratch: &mut [u8],
    prev: Option<&SliceHeader>,
) -> Result<SliceHeader> {
    let hdr = NalHeader::parse(nal)?;
    let payload = nal.get(2..).ok_or(Error::Overrun)?;
    let n = unescape_prefix(payload, scratch);
    let rbsp = scratch.get(..n).ok_or(Error::BufferTooSmall)?;
    parse_slice_rbsp(ps, hdr, rbsp, prev, None)
}
