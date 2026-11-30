//! Video and sequence parameter sets (7.3.2.1, 7.3.2.2), PTL, VUI and HRD parsing.
use crate::bits::BitReader;
use crate::rps::{parse_st_rps, StRps};
use crate::scaling::ScalingList;
use crate::util::{rd, wr};
use crate::{Error, Result};

/// Maximum picture width/height in luma samples.
pub const MAX_WIDTH: u32 = 8192;
/// Maximum picture height in luma samples (8192x4320 area limit also applies).
pub const MAX_HEIGHT: u32 = 8192;
/// Maximum luma sample count (8192 x 4320).
pub const MAX_LUMA_SAMPLES: u32 = 8192 * 4320;
/// Maximum PicSizeInCtbsY accepted.
pub const MAX_PIC_SIZE_IN_CTBS: u32 = 144_000;

/// Minimal VPS.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Vps {
    /// vps_video_parameter_set_id.
    pub id: u8,
    /// vps_max_layers_minus1.
    pub max_layers_minus1: u8,
    /// vps_max_sub_layers_minus1.
    pub max_sub_layers_minus1: u8,
    /// vps_temporal_id_nesting_flag.
    pub temporal_id_nesting: bool,
}

impl Vps {
    /// Parse a VPS RBSP (after the 2-byte NAL header).
    pub fn parse(rbsp: &[u8]) -> Result<Vps> {
        let mut r = BitReader::new(rbsp);
        let id = r.u(4)? as u8;
        r.skip(2)?; // base_layer_internal/available
        let max_layers_minus1 = r.u(6)? as u8;
        let max_sub_layers_minus1 = r.u(3)? as u8;
        if max_sub_layers_minus1 > 6 {
            return Err(Error::Invalid);
        }
        let temporal_id_nesting = r.flag()?;
        if r.u(16)? != 0xffff {
            return Err(Error::Invalid);
        }
        Ok(Vps {
            id,
            max_layers_minus1,
            max_sub_layers_minus1,
            temporal_id_nesting,
        })
    }
}

/// General profile/tier/level information.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ptl {
    /// general_profile_space.
    pub profile_space: u8,
    /// general_tier_flag.
    pub tier: bool,
    /// general_profile_idc.
    pub profile_idc: u8,
    /// general_profile_compatibility_flag[0..32] (bit 31-j = flag j).
    pub compat_flags: u32,
    /// general_level_idc.
    pub level_idc: u8,
}

fn parse_ptl(r: &mut BitReader<'_>, max_sub_layers_minus1: u32) -> Result<Ptl> {
    let profile_space = r.u(2)? as u8;
    let tier = r.flag()?;
    let profile_idc = r.u(5)? as u8;
    let compat_flags = r.u(32)?;
    r.skip(4 + 43 + 1)?;
    let level_idc = r.u(8)? as u8;
    let mut prof = [false; 8];
    let mut lev = [false; 8];
    for i in 0..max_sub_layers_minus1 as usize {
        wr(&mut prof, i, r.flag()?);
        wr(&mut lev, i, r.flag()?);
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            r.skip(2)?;
        }
    }
    for i in 0..max_sub_layers_minus1 as usize {
        if rd(&prof, i) {
            r.skip(88)?;
        }
        if rd(&lev, i) {
            r.skip(8)?;
        }
    }
    Ok(Ptl {
        profile_space,
        tier,
        profile_idc,
        compat_flags,
        level_idc,
    })
}

fn parse_sub_layer_hrd(r: &mut BitReader<'_>, cpb_cnt: u32, sub_pic: bool) -> Result<()> {
    for _ in 0..=cpb_cnt {
        r.ue()?;
        r.ue()?;
        if sub_pic {
            r.ue()?;
            r.ue()?;
        }
        r.flag()?;
    }
    Ok(())
}

fn parse_hrd(r: &mut BitReader<'_>, common: bool, max_sub_layers_minus1: u32) -> Result<()> {
    let mut nal = false;
    let mut vcl = false;
    let mut sub_pic = false;
    if common {
        nal = r.flag()?;
        vcl = r.flag()?;
        if nal || vcl {
            sub_pic = r.flag()?;
            if sub_pic {
                r.skip(8 + 5 + 1 + 5)?;
            }
            r.skip(8)?;
            if sub_pic {
                r.skip(4)?;
            }
            r.skip(15)?;
        }
    }
    for _ in 0..=max_sub_layers_minus1 {
        let fixed_general = r.flag()?;
        let fixed_cvs = if fixed_general { true } else { r.flag()? };
        let mut low_delay = false;
        if fixed_cvs {
            r.ue()?;
        } else {
            low_delay = r.flag()?;
        }
        let mut cpb_cnt = 0;
        if !low_delay {
            cpb_cnt = r.ue_max(31)?;
        }
        if nal {
            parse_sub_layer_hrd(r, cpb_cnt, sub_pic)?;
        }
        if vcl {
            parse_sub_layer_hrd(r, cpb_cnt, sub_pic)?;
        }
    }
    Ok(())
}

fn parse_vui(r: &mut BitReader<'_>, max_sub_layers_minus1: u32) -> Result<()> {
    if r.flag()? && r.u(8)? == 255 {
        r.skip(32)?;
    }
    if r.flag()? {
        r.skip(1)?;
    }
    if r.flag()? {
        r.skip(4)?;
        if r.flag()? {
            r.skip(24)?;
        }
    }
    if r.flag()? {
        r.ue()?;
        r.ue()?;
    }
    r.skip(3)?;
    if r.flag()? {
        for _ in 0..4 {
            r.ue()?;
        }
    }
    if r.flag()? {
        r.skip(64)?;
        if r.flag()? {
            r.ue()?;
        }
        if r.flag()? {
            parse_hrd(r, true, max_sub_layers_minus1)?;
        }
    }
    if r.flag()? {
        r.skip(3)?;
        for _ in 0..5 {
            r.ue()?;
        }
    }
    Ok(())
}

/// SPS range extension flags (7.3.2.2.2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpsRangeExt {
    /// transform_skip_rotation_enabled_flag.
    pub transform_skip_rotation: bool,
    /// transform_skip_context_enabled_flag.
    pub transform_skip_context: bool,
    /// implicit_rdpcm_enabled_flag.
    pub implicit_rdpcm: bool,
    /// explicit_rdpcm_enabled_flag.
    pub explicit_rdpcm: bool,
    /// extended_precision_processing_flag.
    pub extended_precision: bool,
    /// intra_smoothing_disabled_flag.
    pub intra_smoothing_disabled: bool,
    /// high_precision_offsets_enabled_flag.
    pub high_precision_offsets: bool,
    /// persistent_rice_adaptation_enabled_flag.
    pub persistent_rice_adaptation: bool,
    /// cabac_bypass_alignment_enabled_flag.
    pub cabac_bypass_alignment: bool,
}

/// Sequence parameter set with derived values. Roughly 6-7 KB; keep it in
/// caller-provided storage ([`crate::ParamSets`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sps {
    /// sps_seq_parameter_set_id.
    pub id: u8,
    /// sps_video_parameter_set_id.
    pub vps_id: u8,
    /// sps_max_sub_layers_minus1.
    pub max_sub_layers_minus1: u8,
    /// Profile/tier/level.
    pub ptl: Ptl,
    /// chroma_format_idc.
    pub chroma_format_idc: u8,
    /// separate_colour_plane_flag.
    pub separate_colour_plane: bool,
    /// ChromaArrayType.
    pub chroma_array_type: u8,
    /// pic_width_in_luma_samples.
    pub width: u32,
    /// pic_height_in_luma_samples.
    pub height: u32,
    /// Conformance window offsets (left, right, top, bottom) in chroma units.
    pub conf_win: [u32; 4],
    /// BitDepthY.
    pub bit_depth_luma: u8,
    /// BitDepthC.
    pub bit_depth_chroma: u8,
    /// log2_max_pic_order_cnt_lsb_minus4 + 4.
    pub log2_max_poc_lsb: u8,
    /// sps_max_dec_pic_buffering_minus1 per sub-layer.
    pub max_dec_pic_buffering_minus1: [u8; 8],
    /// sps_max_num_reorder_pics per sub-layer.
    pub max_num_reorder_pics: [u8; 8],
    /// sps_max_latency_increase_plus1 per sub-layer.
    pub max_latency_increase_plus1: [u32; 8],
    /// MinCbLog2SizeY.
    pub log2_min_cb: u8,
    /// CtbLog2SizeY.
    pub log2_ctb: u8,
    /// MinTbLog2SizeY.
    pub log2_min_tb: u8,
    /// MaxTbLog2SizeY.
    pub log2_max_tb: u8,
    /// max_transform_hierarchy_depth_inter.
    pub max_transform_hierarchy_depth_inter: u8,
    /// max_transform_hierarchy_depth_intra.
    pub max_transform_hierarchy_depth_intra: u8,
    /// scaling_list_enabled_flag.
    pub scaling_list_enabled: bool,
    /// Explicit SPS scaling lists (None: defaults when enabled).
    pub scaling_list: Option<ScalingList>,
    /// amp_enabled_flag.
    pub amp_enabled: bool,
    /// sample_adaptive_offset_enabled_flag.
    pub sao_enabled: bool,
    /// pcm_enabled_flag.
    pub pcm_enabled: bool,
    /// PcmBitDepthY.
    pub pcm_bit_depth_luma: u8,
    /// PcmBitDepthC.
    pub pcm_bit_depth_chroma: u8,
    /// Log2MinIpcmCbSizeY.
    pub log2_min_pcm_cb: u8,
    /// Log2MaxIpcmCbSizeY.
    pub log2_max_pcm_cb: u8,
    /// pcm_loop_filter_disabled_flag.
    pub pcm_loop_filter_disabled: bool,
    /// num_short_term_ref_pic_sets.
    pub num_st_rps: u8,
    /// The short-term RPS candidates.
    pub st_rps: [StRps; 64],
    /// long_term_ref_pics_present_flag.
    pub long_term_ref_pics_present: bool,
    /// num_long_term_ref_pics_sps.
    pub num_long_term_ref_pics_sps: u8,
    /// lt_ref_pic_poc_lsb_sps.
    pub lt_ref_pic_poc_lsb_sps: [u16; 32],
    /// Bit i = used_by_curr_pic_lt_sps_flag[i].
    pub used_by_curr_pic_lt_sps: u32,
    /// sps_temporal_mvp_enabled_flag.
    pub temporal_mvp_enabled: bool,
    /// strong_intra_smoothing_enabled_flag.
    pub strong_intra_smoothing: bool,
    /// vui_parameters_present_flag.
    pub vui_present: bool,
    /// sps_range_extension_flag etc.: (range, multilayer, 3d, scc) present flags.
    pub extension_flags: [bool; 4],
    /// Range extension flags (valid when `extension_flags[0]`).
    pub range_ext: SpsRangeExt,
}

impl Sps {
    /// CtbSizeY.
    pub fn ctb_size(&self) -> u32 {
        1 << self.log2_ctb
    }
    /// PicWidthInCtbsY.
    pub fn pic_width_in_ctbs(&self) -> u32 {
        self.width.div_ceil(self.ctb_size())
    }
    /// PicHeightInCtbsY.
    pub fn pic_height_in_ctbs(&self) -> u32 {
        self.height.div_ceil(self.ctb_size())
    }
    /// PicSizeInCtbsY.
    pub fn pic_size_in_ctbs(&self) -> u32 {
        self.pic_width_in_ctbs() * self.pic_height_in_ctbs()
    }
    /// MaxPicOrderCntLsb.
    pub fn max_poc_lsb(&self) -> u32 {
        1 << self.log2_max_poc_lsb
    }
    /// QpBdOffsetY.
    pub fn qp_bd_offset_y(&self) -> i32 {
        6 * (i32::from(self.bit_depth_luma) - 8)
    }
    /// QpBdOffsetC.
    pub fn qp_bd_offset_c(&self) -> i32 {
        6 * (i32::from(self.bit_depth_chroma) - 8)
    }
    /// Short-term RPS candidate `i`.
    pub fn st_rps_at(&self, i: usize) -> Option<&StRps> {
        if i < usize::from(self.num_st_rps) {
            self.st_rps.get(i)
        } else {
            None
        }
    }

    /// Parse an SPS RBSP (after the 2-byte NAL header).
    pub fn parse(rbsp: &[u8]) -> Result<Sps> {
        let mut r = BitReader::new(rbsp);
        let vps_id = r.u(4)? as u8;
        let max_sub_layers_minus1 = r.u(3)?;
        if max_sub_layers_minus1 > 6 {
            return Err(Error::Invalid);
        }
        r.skip(1)?; // temporal_id_nesting
        let ptl = parse_ptl(&mut r, max_sub_layers_minus1)?;
        let id = r.ue_max(15)? as u8;
        let chroma_format_idc = r.ue_max(3)? as u8;
        let separate_colour_plane = if chroma_format_idc == 3 {
            r.flag()?
        } else {
            false
        };
        let chroma_array_type = if separate_colour_plane {
            0
        } else {
            chroma_format_idc
        };
        let width = r.ue_max(MAX_WIDTH)?;
        let height = r.ue_max(MAX_HEIGHT)?;
        if width == 0
            || height == 0
            || u64::from(width) * u64::from(height) > u64::from(MAX_LUMA_SAMPLES)
        {
            return Err(Error::TooLarge);
        }
        let mut conf_win = [0u32; 4];
        if r.flag()? {
            for c in conf_win.iter_mut() {
                *c = r.ue_max(MAX_WIDTH)?;
            }
        }
        let bit_depth_luma = r.ue_max(8)? as u8 + 8;
        let bit_depth_chroma = r.ue_max(8)? as u8 + 8;
        let log2_max_poc_lsb = r.ue_max(12)? as u8 + 4;
        let sub_layer_ordering_info_present = r.flag()?;
        let mut dpb = [0u8; 8];
        let mut reorder = [0u8; 8];
        let mut latency = [0u32; 8];
        let first = if sub_layer_ordering_info_present {
            0
        } else {
            max_sub_layers_minus1 as usize
        };
        for i in first..=max_sub_layers_minus1 as usize {
            let d = r.ue_max(15)? as u8;
            let n = r.ue_max(u32::from(d))? as u8;
            let l = r.ue()?;
            wr(&mut dpb, i, d);
            wr(&mut reorder, i, n);
            wr(&mut latency, i, l);
        }
        if !sub_layer_ordering_info_present {
            let top = max_sub_layers_minus1 as usize;
            for i in 0..top {
                let (a, b, c) = (rd(&dpb, top), rd(&reorder, top), rd(&latency, top));
                wr(&mut dpb, i, a);
                wr(&mut reorder, i, b);
                wr(&mut latency, i, c);
            }
        }
        let log2_min_cb = r.ue_max(3)? as u8 + 3;
        let log2_ctb = log2_min_cb + r.ue_max(3)? as u8;
        let log2_min_tb = r.ue_max(3)? as u8 + 2;
        let log2_max_tb = log2_min_tb + r.ue_max(3)? as u8;
        if !(4..=6).contains(&log2_ctb)
            || log2_min_tb >= log2_min_cb
            || log2_max_tb > log2_ctb.min(5)
        {
            return Err(Error::Invalid);
        }
        let min_cb = 1u32 << log2_min_cb;
        if width % min_cb != 0 || height % min_cb != 0 {
            return Err(Error::Invalid);
        }
        let max_depth = u32::from(log2_ctb - log2_min_tb);
        let max_transform_hierarchy_depth_inter = r.ue_max(max_depth)? as u8;
        let max_transform_hierarchy_depth_intra = r.ue_max(max_depth)? as u8;
        let scaling_list_enabled = r.flag()?;
        let mut scaling_list = None;
        if scaling_list_enabled && r.flag()? {
            scaling_list = Some(ScalingList::parse(&mut r, chroma_format_idc)?);
        }
        let amp_enabled = r.flag()?;
        let sao_enabled = r.flag()?;
        let pcm_enabled = r.flag()?;
        let (mut pcm_bit_depth_luma, mut pcm_bit_depth_chroma) = (0, 0);
        let (mut log2_min_pcm_cb, mut log2_max_pcm_cb) = (0, 0);
        let mut pcm_loop_filter_disabled = false;
        if pcm_enabled {
            pcm_bit_depth_luma = r.u(4)? as u8 + 1;
            pcm_bit_depth_chroma = r.u(4)? as u8 + 1;
            if pcm_bit_depth_luma > bit_depth_luma || pcm_bit_depth_chroma > bit_depth_chroma {
                return Err(Error::Invalid);
            }
            log2_min_pcm_cb = r.ue_max(2)? as u8 + 3;
            log2_max_pcm_cb = log2_min_pcm_cb + r.ue_max(2)? as u8;
            if log2_max_pcm_cb > log2_ctb.min(5) {
                return Err(Error::Invalid);
            }
            pcm_loop_filter_disabled = r.flag()?;
        }
        let num_st_rps = r.ue_max(64)? as usize;
        let mut st_rps = [StRps::default(); 64];
        for i in 0..num_st_rps {
            let s = parse_st_rps(&mut r, i, num_st_rps, st_rps.get(..i).unwrap_or(&[]))?;
            wr(&mut st_rps, i, s);
        }
        let long_term_ref_pics_present = r.flag()?;
        let mut num_long_term_ref_pics_sps = 0u8;
        let mut lt_ref_pic_poc_lsb_sps = [0u16; 32];
        let mut used_by_curr_pic_lt_sps = 0u32;
        if long_term_ref_pics_present {
            num_long_term_ref_pics_sps = r.ue_max(32)? as u8;
            for i in 0..usize::from(num_long_term_ref_pics_sps) {
                wr(
                    &mut lt_ref_pic_poc_lsb_sps,
                    i,
                    r.u(u32::from(log2_max_poc_lsb))? as u16,
                );
                if r.flag()? {
                    used_by_curr_pic_lt_sps |= 1 << i;
                }
            }
        }
        let temporal_mvp_enabled = r.flag()?;
        let strong_intra_smoothing = r.flag()?;
        let vui_present = r.flag()?;
        if vui_present {
            parse_vui(&mut r, max_sub_layers_minus1)?;
        }
        let mut extension_flags = [false; 4];
        let mut range_ext = SpsRangeExt::default();
        if r.flag()? {
            for f in extension_flags.iter_mut() {
                *f = r.flag()?;
            }
            r.skip(4)?;
            if rd(&extension_flags, 0) {
                range_ext = SpsRangeExt {
                    transform_skip_rotation: r.flag()?,
                    transform_skip_context: r.flag()?,
                    implicit_rdpcm: r.flag()?,
                    explicit_rdpcm: r.flag()?,
                    extended_precision: r.flag()?,
                    intra_smoothing_disabled: r.flag()?,
                    high_precision_offsets: r.flag()?,
                    persistent_rice_adaptation: r.flag()?,
                    cabac_bypass_alignment: r.flag()?,
                };
            }
        }
        let sps = Sps {
            id,
            vps_id,
            max_sub_layers_minus1: max_sub_layers_minus1 as u8,
            ptl,
            chroma_format_idc,
            separate_colour_plane,
            chroma_array_type,
            width,
            height,
            conf_win,
            bit_depth_luma,
            bit_depth_chroma,
            log2_max_poc_lsb,
            max_dec_pic_buffering_minus1: dpb,
            max_num_reorder_pics: reorder,
            max_latency_increase_plus1: latency,
            log2_min_cb,
            log2_ctb,
            log2_min_tb,
            log2_max_tb,
            max_transform_hierarchy_depth_inter,
            max_transform_hierarchy_depth_intra,
            scaling_list_enabled,
            scaling_list,
            amp_enabled,
            sao_enabled,
            pcm_enabled,
            pcm_bit_depth_luma,
            pcm_bit_depth_chroma,
            log2_min_pcm_cb,
            log2_max_pcm_cb,
            pcm_loop_filter_disabled,
            num_st_rps: num_st_rps as u8,
            st_rps,
            long_term_ref_pics_present,
            num_long_term_ref_pics_sps,
            lt_ref_pic_poc_lsb_sps,
            used_by_curr_pic_lt_sps,
            temporal_mvp_enabled,
            strong_intra_smoothing,
            vui_present,
            extension_flags,
            range_ext,
        };
        if sps.pic_size_in_ctbs() > MAX_PIC_SIZE_IN_CTBS {
            return Err(Error::TooLarge);
        }
        Ok(sps)
    }
}
