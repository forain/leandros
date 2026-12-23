//! Stateful HEVC front-end core (pure logic, host-testable and fuzzed).
//!
//! Turns Annex-B byte chunks (V4L2 OUTPUT buffers) into hardware picture jobs and
//! output-order frame events: NAL split, parameter sets, slice headers, POC/RPS/DPB
//! (`hevcparse`), job planning (`job::build_plan`) and bumping. The hardware and the
//! frame memory sit behind [`Backend`]; the kernel glue is `kernel/src/v4l2/hevc_stateful.rs`.
//!
//! Security: every byte here is untrusted. No unwrap/expect/panic/unchecked indexing, all
//! loops are bounded by the input length or a constant, every size is capped. Malformed
//! input only sets [`Outcome::damaged`]. The fuzz harness is `lib/hevcparse/examples/fuzz.rs`.
#![deny(clippy::indexing_slicing, clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![deny(clippy::unreachable, clippy::todo, clippy::unimplemented)]

use super::job::{self, DpbEntry, Plan, Pps as JPps, ScalingMatrix, Slice as JSlice, Sps as JSps};
use alloc::collections::VecDeque;
pub use hevcparse::Sequencer;
use alloc::vec::Vec;
use hevcparse::dpb::NO_SLOT;
use hevcparse::nal::{nal_type, rbsp_to_escaped, split_annexb, unescape_prefix, unescape_with_positions};
use hevcparse::{BitReader, NalEvent, NalHeader, SliceHeader, SliceType};

/// V4L2 timestamp (seconds, microseconds).
pub type Ts = (u64, u64);

/// Largest picture dimension the front-end accepts (matches the V4L2 framework's cap).
pub const MAX_DIM: u32 = 4096;
/// Slice segments held for one picture.
pub const MAX_SLICES: usize = 600;
/// Slice bytes held for one picture.
pub const MAX_PIC_BYTES: usize = 24 << 20;
/// An incomplete trailing NAL carried to the next chunk, and the backlog after a source change.
pub const MAX_CARRY: usize = 24 << 20;
/// NAL units processed per chunk (bounds the work of one push).
pub const MAX_NALS: usize = 20_000;
/// Remembered per-picture timestamps.
const INFO_CAP: usize = 64;

/// Geometry of a stream: coded size plus the visible (cropped) rectangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Geom {
    pub w: u32,
    pub h: u32,
    pub x0: u32,
    pub y0: u32,
    pub vw: u32,
    pub vh: u32,
    /// 10 bits per sample (Main10): the frame is in packed 10-bit columns.
    pub ten: bool,
}

impl Geom {
    /// Frames of both have the same layout: one can be a reference of the other.
    pub fn same_frame(&self, o: &Geom) -> bool { self.w == o.w && self.h == o.h && self.ten == o.ten }
}

/// One picture for the hardware. Slice NALs were staged by [`Backend::stage`] at `plan`'s addresses.
pub struct PicJob {
    pub plan: Plan,
    /// DPB slot of the picture being decoded.
    pub slot: u8,
    pub poc: i32,
    pub geom: Geom,
    /// The picture needs a motion-vector side buffer (temporal MVP).
    pub need_mv: bool,
    /// Slots read as references (substituted by `slot` where the stream's reference is missing).
    pub refs: Vec<u8>,
    /// A reference picture was missing.
    pub degraded: bool,
}

/// Hardware and frame memory.
pub trait Backend {
    /// Copy the slice NALs into memory the decoder can read; push one bus address per NAL.
    fn stage(&mut self, nals: &[&[u8]], addrs: &mut Vec<u64>) -> bool;
    /// Decode `job` into a fresh frame bound to `job.slot` (the staging memory is released).
    fn decode(&mut self, job: &PicJob) -> bool;
    /// The frame now in `slot` left the DPB for output.
    fn output(&mut self, slot: u8, poc: i32, ts: Ts, err: bool, geom: &Geom);
}

/// Result of one push/resume.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// The stream geometry changed (or appeared): the rest of the chunk is held until `resume`.
    pub source: Option<Geom>,
    /// Something in the chunk was malformed, unsupported or failed.
    pub damaged: bool,
}

struct PendingPic {
    slot: u8,
    user_id: u32,
    slices: Vec<(Vec<u8>, SliceHeader, hevcparse::dpb::RefLists)>,
    bytes: usize,
}

/// Per-session state (the large `Sequencer` is passed in by the caller).
pub struct Front {
    announced: Option<Geom>,
    pic: Option<PendingPic>,
    carry: Vec<u8>,
    /// Timestamp of the buffer the carried NAL started in: its picture's, whatever follows.
    carry_ts: Ts,
    backlog: Vec<u8>,
    /// The first bytes of the backlog that come from a carried NAL, and their timestamp.
    backlog_head: (usize, Ts),
    backlog_ts: Ts,
    backlog_more: bool,
    info: VecDeque<(u32, Ts, bool)>,
    scratch: Vec<u8>,
    skip_pic: bool,
    /// Main10 streams are decoded, too.
    main10: bool,
}

impl Default for Front {
    fn default() -> Self { Self::new() }
}

fn geom_of(sps: &hevcparse::Sps) -> Geom {
    let [l, r, t, b] = sps.conf_win;
    let (cl, cr, ct, cb) = (l.saturating_mul(2), r.saturating_mul(2), t.saturating_mul(2), b.saturating_mul(2));
    let ten = sps.bit_depth_luma == 10;
    let vw = sps.width.saturating_sub(cl.saturating_add(cr));
    let vh = sps.height.saturating_sub(ct.saturating_add(cb));
    if vw == 0 || vh == 0 || vw > sps.width || vh > sps.height {
        return Geom { w: sps.width, h: sps.height, x0: 0, y0: 0, vw: sps.width, vh: sps.height, ten };
    }
    Geom { w: sps.width, h: sps.height, x0: cl, y0: ct, vw, vh, ten }
}

/// Whether the SPS is something the decoder block can produce NV12 from, or P010 with `main10`.
fn supported(sps: &hevcparse::Sps, main10: bool) -> bool {
    sps.chroma_format_idc == 1 && !sps.separate_colour_plane && sps.bit_depth_luma == sps.bit_depth_chroma
        && (sps.bit_depth_luma == 8 || (main10 && sps.bit_depth_luma == 10))
        && sps.width >= 16 && sps.height >= 16 && sps.width <= MAX_DIM && sps.height <= MAX_DIM
}

/// A NAL's offset inside `data` (both are views of the same chunk).
fn offset_in(data: &[u8], nal: &[u8]) -> usize {
    (nal.as_ptr() as usize).wrapping_sub(data.as_ptr() as usize)
}

impl Front {
    pub fn new() -> Front {
        Front {
            announced: None, pic: None, carry: Vec::new(), carry_ts: (0, 0), backlog: Vec::new(), backlog_head: (0, (0, 0)), backlog_ts: (0, 0), backlog_more: false,
            info: VecDeque::new(), scratch: alloc::vec![0u8; 65536], skip_pic: false,
            main10: false,
        }
    }

    /// Decode 10-bit streams, too (off in `new`: they are damaged input then).
    pub fn set_main10(&mut self, on: bool) { self.main10 = on; }

    /// Geometry the consumer has been told about.
    pub fn announced(&self) -> Option<Geom> { self.announced }
    /// Bytes held back (incomplete NAL or the tail after a source change).
    pub fn held(&self) -> usize { self.carry.len().saturating_add(self.backlog.len()) }
    pub fn has_backlog(&self) -> bool { !self.backlog.is_empty() }

    /// Seek: drop everything in flight (parameter sets stay, the next picture must be an IRAP).
    pub fn reset(&mut self, seq: &mut Sequencer) {
        self.pic = None;
        self.carry.clear();
        self.backlog.clear();
        self.info.clear();
        self.skip_pic = false;
        seq.dpb.reset();
    }

    /// Forget the announced geometry (the consumer reset its format).
    pub fn forget_geometry(&mut self) { self.announced = None; }

    /// End of stream: decode what is pending and output every frame; the next picture starts a new sequence.
    pub fn drain(&mut self, seq: &mut Sequencer, be: &mut dyn Backend) -> Outcome {
        let mut out = Outcome::default();
        self.finish_carry(seq, be, &mut out);
        self.flush_picture(seq, be, &mut out);
        if seq.dpb.end_of_sequence().is_err() { out.damaged = true; seq.dpb.reset(); }
        self.drain_out(seq, be);
        out
    }

    /// Feed one chunk of Annex-B bytes. `more`: the chunk filled its buffer, so the last NAL may continue
    /// in the next chunk.
    pub fn push(&mut self, seq: &mut Sequencer, data: &[u8], ts: Ts, more: bool, be: &mut dyn Backend) -> Outcome {
        let mut out = Outcome::default();
        if !self.backlog.is_empty() {
            // A source change is pending: keep the stream order, append behind the backlog.
            if self.backlog.len().saturating_add(data.len()) > MAX_CARRY { out.damaged = true; return out; }
            self.backlog.extend_from_slice(data);
            self.backlog_ts = ts;
            self.backlog_more = more;
            return out;
        }
        if self.carry.is_empty() {
            self.process(seq, data, (0, ts), ts, more, be, &mut out);
        } else {
            if self.carry.len().saturating_add(data.len()) > MAX_CARRY {
                self.carry.clear();
                out.damaged = true;
                self.process(seq, data, (0, ts), ts, more, be, &mut out);
            } else {
                let mut joined = core::mem::take(&mut self.carry);
                let head = (joined.len(), self.carry_ts);
                joined.extend_from_slice(data);
                self.process(seq, &joined, head, ts, more, be, &mut out);
            }
        }
        out
    }

    /// Continue with the bytes held back by a source change.
    pub fn resume(&mut self, seq: &mut Sequencer, be: &mut dyn Backend) -> Outcome {
        let mut out = Outcome::default();
        let data = core::mem::take(&mut self.backlog);
        if data.is_empty() { return out; }
        let (ts, more) = (self.backlog_ts, self.backlog_more);
        let head = self.backlog_head;
        self.process(seq, &data, head, ts, more, be, &mut out);
        out
    }

    fn finish_carry(&mut self, seq: &mut Sequencer, be: &mut dyn Backend, out: &mut Outcome) {
        let c = core::mem::take(&mut self.carry);
        if !c.is_empty() { self.process(seq, &c, (0, self.carry_ts), self.carry_ts, false, be, out); }
    }

    /// `head`: a NAL starting in the first `head.0` bytes was carried over from an earlier buffer and
    /// has the timestamp `head.1`; the rest has `ts`.
    #[allow(clippy::too_many_arguments)]
    fn process(&mut self, seq: &mut Sequencer, data: &[u8], head: (usize, Ts), ts: Ts, more: bool, be: &mut dyn Backend, out: &mut Outcome) {
        let mut count = 0usize;
        for nal in split_annexb(data) {
            count += 1;
            if count > MAX_NALS { out.damaged = true; break; }
            let off = offset_in(data, nal);
            let nal_ts = if off < head.0 { head.1 } else { ts };
            if more && data.get(off.saturating_add(nal.len())..).is_some_and(|t| t.iter().all(|b| *b == 0)) {
                // The chunk ends inside this NAL: carry it (with its start code) to the next chunk.
                if let Some(tail) = data.get(off.saturating_sub(3)..) {
                    if tail.len() <= MAX_CARRY { self.carry = tail.to_vec(); self.carry_ts = nal_ts; } else { out.damaged = true; }
                }
                return;
            }
            if let Some(g) = self.nal(seq, nal, nal_ts, be, out) {
                // Hold the rest (starting at this NAL) until the consumer has reconfigured.
                let rest = data.get(off.saturating_sub(3)..).unwrap_or(&[]);
                if rest.len() <= MAX_CARRY {
                    self.backlog = rest.to_vec();
                    self.backlog_head = (head.0.saturating_sub(off.saturating_sub(3)), head.1);
                    self.backlog_ts = ts;
                    self.backlog_more = more;
                } else {
                    out.damaged = true;
                }
                out.source = Some(g);
                return;
            }
        }
        if !more {
            // The chunk is a whole access unit (or more): decode the picture now.
            self.flush_picture(seq, be, out);
        }
    }

    /// Process one NAL. `Some(geom)` = a source change before this NAL (it was not consumed).
    fn nal(&mut self, seq: &mut Sequencer, nal: &[u8], ts: Ts, be: &mut dyn Backend, out: &mut Outcome) -> Option<Geom> {
        let Ok(h) = NalHeader::parse(nal) else { out.damaged = true; return None };
        if h.layer_id != 0 { return None; }
        let t = h.nal_type;
        let is_slice = t <= nal_type::RASL_R || (nal_type::BLA_W_LP..=nal_type::CRA).contains(&t);
        // Picture boundary: anything but a continuation slice or a suffix SEI ends the pending picture.
        let first = is_slice && nal.get(2).is_some_and(|b| b & 0x80 != 0);
        if first || (!is_slice && t != 40) { self.flush_picture(seq, be, out); }
        if is_slice && first {
            self.skip_pic = false;
            match self.peek_geom(seq, nal) {
                Peek::Bad => { out.damaged = true; self.skip_pic = true; return None; }
                Peek::Unsupported => { out.damaged = true; self.skip_pic = true; return None; }
                Peek::Geom(g) => {
                    if self.announced != Some(g) {
                        // New resolution: finish the old sequence first so its frames go out in the old format.
                        if self.announced.is_some() {
                            if seq.dpb.end_of_sequence().is_err() { seq.dpb.reset(); out.damaged = true; }
                            self.drain_out(seq, be);
                        }
                        self.announced = Some(g);
                        return Some(g);
                    }
                }
            }
        } else if is_slice && self.skip_pic {
            return None;
        }
        match seq.feed(nal, &mut self.scratch) {
            Ok(NalEvent::Slice(ev)) => {
                let Some(start) = ev.start else {
                    match self.pic.as_mut() {
                        Some(p) => {
                            if p.slices.len() >= MAX_SLICES || p.bytes.saturating_add(nal.len()) > MAX_PIC_BYTES {
                                out.damaged = true;
                            } else {
                                p.bytes = p.bytes.saturating_add(nal.len());
                                p.slices.push((nal.to_vec(), ev.hdr, ev.lists));
                            }
                        }
                        None => out.damaged = true,
                    }
                    return None;
                };
                let user_id = seq.next_user_id.wrapping_sub(1);
                if start.missing_refs > 0 { out.damaged = true; }
                self.note_info(user_id, ts, start.missing_refs > 0);
                self.drain_out(seq, be);
                self.pic = Some(PendingPic { slot: start.slot, user_id, slices: alloc::vec![(nal.to_vec(), ev.hdr, ev.lists)], bytes: nal.len() });
            }
            Ok(NalEvent::EndOfSequence) | Ok(NalEvent::ParamSet) | Ok(NalEvent::Ignored) | Ok(NalEvent::Skipped) => {
                self.drain_out(seq, be);
            }
            Err(_) => out.damaged = true,
        }
        None
    }

    fn note_info(&mut self, id: u32, ts: Ts, err: bool) {
        if self.info.len() >= INFO_CAP { self.info.pop_front(); }
        self.info.push_back((id, ts, err));
    }

    fn drain_out(&mut self, seq: &mut Sequencer, be: &mut dyn Backend) {
        let mut guard = 0;
        while let Some(o) = seq.dpb.pop_output() {
            guard += 1;
            if guard > 64 { break; }
            let (ts, err) = self.info.iter().find(|i| i.0 == o.user_id).map_or(((0, 0), false), |i| (i.1, i.2));
            let g = self.announced.unwrap_or_default();
            be.output(o.slot, o.poc, ts, err, &g);
        }
    }

    /// Read first_slice/no_output_of_prior_pics/pps_id of a first slice and derive the geometry.
    fn peek_geom(&mut self, seq: &Sequencer, nal: &[u8]) -> Peek {
        let Some(payload) = nal.get(2..) else { return Peek::Bad };
        let n = unescape_prefix(payload, &mut self.scratch);
        let Some(rbsp) = self.scratch.get(..n) else { return Peek::Bad };
        let mut r = BitReader::new(rbsp);
        let Ok(_first) = r.flag() else { return Peek::Bad };
        let Ok(h) = NalHeader::parse(nal) else { return Peek::Bad };
        if h.is_irap() && r.flag().is_err() { return Peek::Bad; }
        let Ok(pps_id) = r.ue() else { return Peek::Bad };
        let Some(pps) = u8::try_from(pps_id).ok().and_then(|i| seq.ps.pps(i)) else { return Peek::Bad };
        let Some(sps) = seq.ps.sps(pps.sps_id) else { return Peek::Bad };
        if !supported(sps, self.main10) { return Peek::Unsupported; }
        Peek::Geom(geom_of(sps))
    }

    /// Decode the pending picture (if any), finish it in the DPB and emit what it released.
    fn flush_picture(&mut self, seq: &mut Sequencer, be: &mut dyn Backend, out: &mut Outcome) {
        if let Some(p) = self.pic.take() {
            let ok = self.decode_pic(seq, &p, be);
            if !ok {
                out.damaged = true;
                if let Some(i) = self.info.iter_mut().find(|i| i.0 == p.user_id) { i.2 = true; }
            }
        }
        if seq.dpb.finish_picture().is_err() { out.damaged = true; seq.dpb.reset(); }
        self.drain_out(seq, be);
    }

    fn decode_pic(&mut self, seq: &Sequencer, p: &PendingPic, be: &mut dyn Backend) -> bool {
        let Some((_, hdr0, _)) = p.slices.first() else { return false };
        let Some(pps) = seq.ps.pps(hdr0.pps_id) else { return false };
        let Some(sps) = seq.ps.sps(pps.sps_id) else { return false };
        if !supported(sps, self.main10) { return false; }
        let Ok(tb) = pps.tile_bounds(sps) else { return false };
        let u = |v: u8| u32::from(v);
        let log2_ctb = u(sps.log2_ctb);
        let jsps = JSps {
            chroma_format_idc: u(sps.chroma_format_idc), width: sps.width, height: sps.height,
            bit_depth_luma_minus8: u(sps.bit_depth_luma).saturating_sub(8), bit_depth_chroma_minus8: u(sps.bit_depth_chroma).saturating_sub(8),
            log2_min_cb_minus3: u(sps.log2_min_cb).saturating_sub(3), log2_diff_max_min_cb: log2_ctb.saturating_sub(u(sps.log2_min_cb)),
            log2_min_tb_minus2: u(sps.log2_min_tb).saturating_sub(2), log2_diff_max_min_tb: u(sps.log2_max_tb).saturating_sub(u(sps.log2_min_tb)),
            max_th_depth_inter: u(sps.max_transform_hierarchy_depth_inter), max_th_depth_intra: u(sps.max_transform_hierarchy_depth_intra),
            pcm_bit_depth_luma_minus1: u(sps.pcm_bit_depth_luma).saturating_sub(1),
            pcm_bit_depth_chroma_minus1: u(sps.pcm_bit_depth_chroma).saturating_sub(1),
            log2_min_pcm_cb_minus3: u(sps.log2_min_pcm_cb).saturating_sub(3),
            log2_diff_max_min_pcm_cb: u(sps.log2_max_pcm_cb).saturating_sub(u(sps.log2_min_pcm_cb)),
            max_sub_layers_minus1: u(sps.max_sub_layers_minus1), separate_colour_plane: sps.separate_colour_plane,
            amp: sps.amp_enabled, pcm: sps.pcm_enabled, pcm_loop_filter_disabled: sps.pcm_loop_filter_disabled,
            scaling_list_enabled: sps.scaling_list_enabled, strong_intra_smoothing: sps.strong_intra_smoothing,
            temporal_mvp: sps.temporal_mvp_enabled,
        };
        let jpps = JPps {
            diff_cu_qp_delta_depth: u(pps.diff_cu_qp_delta_depth), init_qp_minus26: pps.init_qp_minus26,
            cb_qp_offset: i32::from(pps.cb_qp_offset), cr_qp_offset: i32::from(pps.cr_qp_offset),
            log2_parallel_merge_level_minus2: u(pps.log2_parallel_merge_level).saturating_sub(2),
            cu_qp_delta: pps.cu_qp_delta_enabled, transquant_bypass: pps.transquant_bypass_enabled,
            transform_skip: pps.transform_skip_enabled, sign_data_hiding: pps.sign_data_hiding,
            constrained_intra_pred: pps.constrained_intra_pred, weighted_pred: pps.weighted_pred, weighted_bipred: pps.weighted_bipred,
            loop_filter_across_tiles: pps.loop_filter_across_tiles, entropy_coding_sync: pps.entropy_coding_sync_enabled,
            col_bd: tb.col_bd.iter().take(tb.num_cols.saturating_add(1)).copied().collect(),
            row_bd: tb.row_bd.iter().take(tb.num_rows.saturating_add(1)).copied().collect(),
        };
        let scaling = if sps.scaling_list_enabled {
            let dflt;
            let sl = match pps.scaling_list.as_ref().or(sps.scaling_list.as_ref()) {
                Some(s) => s,
                None => { dflt = hevcparse::scaling::ScalingList::default_lists(); &dflt }
            };
            Some(scaling_matrix(sl))
        } else { None };
        let mut dpb = alloc::vec![DpbEntry::default(); 17];
        for (e, f) in dpb.iter_mut().zip(seq.dpb.frames().iter()) {
            *e = DpbEntry { poc: f.poc, long_term: matches!(f.mark, hevcparse::RefMark::LongTerm) };
        }
        let cur_poc = seq.dpb.frames().get(usize::from(p.slot)).map_or(0, |f| f.poc);
        let mut degraded = false;
        let mut refs: Vec<u8> = Vec::new();
        let mut jslices: Vec<JSlice> = Vec::new();
        let mut nals: Vec<&[u8]> = Vec::new();
        let mut esc: Vec<u32> = Vec::new();
        let mut pos: Vec<u32> = Vec::new();
        let mut tmp: Vec<u8> = Vec::new();
        for (nal, hdr, lists) in p.slices.iter() {
            let Some(payload) = nal.get(2..) else { return false };
            tmp.clear();
            tmp.resize(payload.len(), 0);
            pos.clear();
            pos.resize(payload.len() / 3 + 2, 0);
            let np = match unescape_with_positions(payload, &mut tmp, &mut pos) { Ok((_, np)) => np, Err(_) => return false };
            let prefix = pos.get(..np.min(pos.len())).unwrap_or(&[]);
            let off = 2usize.saturating_add(rbsp_to_escaped(prefix, hdr.data_offset));
            if off >= nal.len() { return false; }
            esc.push(off as u32);
            let ld = i32::from(hdr.pred_weight.map_or(0, |w| w.luma_log2_denom));
            let mut js = JSlice {
                slice_type: match hdr.slice_type { SliceType::B => job::SLICE_B, SliceType::P => job::SLICE_P, SliceType::I => job::SLICE_I },
                segment_addr: hdr.slice_segment_address,
                num_ref_idx_active_minus1: [u32::from(hdr.num_ref_idx_active[0]).saturating_sub(1), u32::from(hdr.num_ref_idx_active[1]).saturating_sub(1)],
                five_minus_max_num_merge_cand: 5u32.saturating_sub(u32::from(hdr.max_num_merge_cand)),
                qp_delta: hdr.qp_delta, cb_qp_offset: hdr.cb_qp_offset, cr_qp_offset: hdr.cr_qp_offset,
                beta_offset_div2: i32::from(hdr.beta_offset_div2), tc_offset_div2: i32::from(hdr.tc_offset_div2),
                collocated_ref_idx: u32::from(hdr.collocated_ref_idx), poc: cur_poc,
                cabac_init: hdr.cabac_init, sao_luma: hdr.sao_luma, sao_chroma: hdr.sao_chroma, mvd_l1_zero: hdr.mvd_l1_zero,
                temporal_mvp: hdr.temporal_mvp_enabled, collocated_from_l0: hdr.collocated_from_l0,
                deblocking_disabled: hdr.deblocking_filter_disabled, loop_filter_across_slices: hdr.loop_filter_across_slices,
                dependent: hdr.dependent_slice_segment, data_byte_offset: off as u32, bit_size: (nal.len() as u32).saturating_mul(8),
                ..Default::default()
            };
            for l in 0..2usize {
                let n = lists.len.get(l).copied().map_or(0, usize::from);
                for k in 0..n.min(job::MAX_REFS) {
                    let e = lists.list.get(l).and_then(|x| x.get(k)).copied().unwrap_or_default();
                    let slot = if e.slot == NO_SLOT || e.slot >= 16 { degraded = true; p.slot } else { e.slot };
                    if let Some(d) = js.ref_idx.get_mut(l).and_then(|x| x.get_mut(k)) { *d = slot; }
                    refs.push(slot);
                }
            }
            if let Some(w) = &hdr.pred_weight {
                let cd = i32::from(w.chroma_log2_denom);
                js.weights.luma_log2_denom = u32::from(w.luma_log2_denom);
                js.weights.delta_chroma_log2_denom = cd - ld;
                let g2 = |a: &[[i16; 16]; 2], l: usize, k: usize| a.get(l).and_then(|x| x.get(k)).copied().map_or(0, i32::from);
                let g3 = |a: &[[[i16; 2]; 16]; 2], l: usize, k: usize, c: usize| a.get(l).and_then(|x| x.get(k)).and_then(|x| x.get(c)).copied().map_or(0, i32::from);
                js.weights.delta_luma_weight = core::array::from_fn(|l| core::array::from_fn(|k| g2(&w.luma_weight, l, k) - (1 << ld.clamp(0, 7))));
                js.weights.luma_offset = core::array::from_fn(|l| core::array::from_fn(|k| g2(&w.luma_offset, l, k)));
                js.weights.delta_chroma_weight = core::array::from_fn(|l| core::array::from_fn(|k| core::array::from_fn(|c| g3(&w.chroma_weight, l, k, c) - (1 << cd.clamp(0, 7)))));
                js.weights.chroma_offset = core::array::from_fn(|l| core::array::from_fn(|k| core::array::from_fn(|c| g3(&w.chroma_offset, l, k, c))));
            }
            jslices.push(js);
            nals.push(nal.as_slice());
        }
        let mut addrs: Vec<u64> = Vec::new();
        if !be.stage(&nals, &mut addrs) || addrs.len() != nals.len() { return false; }
        let first_nal = hdr0.nal_type;
        let Ok(plan) = job::build_plan(&jsps, &jpps, &dpb, scaling.as_ref(), &jslices, &addrs, u32::from(first_nal), u32::from(hdr0.temporal_id).saturating_add(1)) else { return false };
        let need_mv = sps.temporal_mvp_enabled;
        let geom = geom_of(sps);
        let jb = PicJob { plan, slot: p.slot, poc: cur_poc, geom, need_mv, refs, degraded };
        be.decode(&jb)
    }
}

enum Peek { Bad, Unsupported, Geom(Geom) }

/// Position (x, y) of entry `i` of the up-right diagonal scan of a `side` x `side` block (6.5.3).
fn diag_pos(side: usize, i: usize) -> (usize, usize) {
    let (mut x, mut y, mut n) = (0usize, 0usize, 0usize);
    loop {
        // One anti-diagonal runs from the bottom-left (x = 0, y = d) up to the top-right.
        let d = x + y;
        let (mut cx, mut cy) = (0usize, d);
        loop {
            if cx < side && cy < side {
                if n == i { return (cx, cy); }
                n += 1;
            }
            if cy == 0 { break; }
            cx += 1;
            cy -= 1;
        }
        x = 0;
        y = d + 1;
        if y > 2 * side { return (0, 0); }
    }
}

/// `ScalingList` stores the coefficients in diagonal scan order (the spec's ScalingList[][][i]); the core wants them in
/// raster order, as the stateless V4L2 control carries them.
fn raster(side: usize, src: &[u8], dst: &mut [u8]) {
    for (i, v) in src.iter().enumerate().take(side * side) {
        let (x, y) = diag_pos(side, i);
        if let Some(d) = dst.get_mut(y * side + x) { *d = *v; }
    }
}

fn scaling_matrix(sl: &hevcparse::scaling::ScalingList) -> ScalingMatrix {
    let mut m = ScalingMatrix { l4: [[16; 16]; 6], l8: [[16; 64]; 6], l16: [[16; 64]; 6], dc16: [16; 6], l32: [[16; 64]; 6], dc32: [16; 6] };
    for (i, d) in m.l4.iter_mut().enumerate() { raster(4, sl.list(0, i), d); }
    for (i, d) in m.l8.iter_mut().enumerate() { raster(8, sl.list(1, i), d); }
    for (i, d) in m.l16.iter_mut().enumerate() { raster(8, sl.list(2, i), d); }
    // 32x32 has two matrices (intra, inter); scaling_list_data() stores them as matrixId 0 and 3 (spec 7.3.4, step 3), the
    // core and the stateless V4L2 control index them 0 and 1.
    for (i, d) in m.l32.iter_mut().take(2).enumerate() { raster(8, sl.list(3, i * 3), d); }
    for (i, d) in m.dc16.iter_mut().enumerate() { *d = sl.dc(2, i); }
    for (i, d) in m.dc32.iter_mut().take(2).enumerate() { *d = sl.dc(3, i * 3); }
    m
}

/// De-SAND: SAND128 column layout (128-byte-wide column stripes, luma rows then chroma rows per
/// stripe, `col_stride` bytes per stripe, chroma starting at row `hh`) to linear NV12.
/// Copies the visible rectangle of `g` into `dst` (`bpl` bytes per line, `dst_h` luma lines).
/// False when anything does not fit.
pub fn desand_nv12(src: &[u8], col_stride: usize, hh: usize, g: &Geom, dst: &mut [u8], bpl: usize, dst_h: usize) -> bool {
    let (x0, y0, w, h) = (g.x0 as usize, g.y0 as usize, g.vw as usize, g.vh as usize);
    if w == 0 || h == 0 || w > bpl || h > dst_h || x0 & 1 != 0 || y0 & 1 != 0 { return false; }
    let ch = h.div_ceil(2);
    let chroma_base = dst_h.saturating_mul(bpl);
    if chroma_base.saturating_add(ch.saturating_mul(bpl)) > dst.len() { return false; }
    for r in 0..h {
        let Some(drow) = dst.get_mut(r * bpl..r * bpl + w) else { return false };
        if !copy_row(src, col_stride, x0, y0 + r, drow) { return false; }
    }
    for r in 0..ch {
        let o = chroma_base + r * bpl;
        let Some(drow) = dst.get_mut(o..o + w) else { return false };
        if !copy_row(src, col_stride, x0, hh + y0 / 2 + r, drow) { return false; }
    }
    true
}

/// One row of `drow.len()` bytes starting at x position `x0` of stripe row `row`.
fn copy_row(src: &[u8], col_stride: usize, x0: usize, row: usize, drow: &mut [u8]) -> bool {
    let mut x = 0usize;
    let total = drow.len();
    while x < total {
        let sx = x0 + x;
        let take = (128 - sx % 128).min(total - x);
        let so = (sx / 128).saturating_mul(col_stride).saturating_add(row.saturating_mul(128)).saturating_add(sx % 128);
        let Some(s) = src.get(so..so.saturating_add(take)) else { return false };
        let Some(d) = drow.get_mut(x..x + take) else { return false };
        d.copy_from_slice(s);
        x += take;
    }
    true
}

/// As [`desand_nv12`] for a 10-bit frame (`sand30`: three samples in a 32-bit word, 96 in a 128-byte row of a column)
/// to linear P010: 16-bit little-endian samples, the 10 bits at the top.
pub fn desand_p010(src: &[u8], col_stride: usize, hh: usize, g: &Geom, dst: &mut [u8], bpl: usize, dst_h: usize) -> bool {
    let (x0, y0, w, h) = (g.x0 as usize, g.y0 as usize, g.vw as usize, g.vh as usize);
    // The chroma row holds whole pairs.
    let cw = w.saturating_add(w & 1);
    if w == 0 || h == 0 || cw.saturating_mul(2) > bpl || h > dst_h || x0 & 1 != 0 || y0 & 1 != 0 { return false; }
    let ch = h.div_ceil(2);
    let chroma_base = dst_h.saturating_mul(bpl);
    if chroma_base.saturating_add(ch.saturating_mul(bpl)) > dst.len() { return false; }
    for r in 0..h {
        let Some(drow) = dst.get_mut(r * bpl..r * bpl + 2 * w) else { return false };
        if !unpack_row(src, col_stride, x0, y0 + r, drow) { return false; }
    }
    for r in 0..ch {
        let o = chroma_base + r * bpl;
        let Some(drow) = dst.get_mut(o..o + 2 * cw) else { return false };
        if !unpack_row(src, col_stride, x0, hh + y0 / 2 + r, drow) { return false; }
    }
    true
}

/// `drow.len() / 2` samples of column row `row`, from sample `x0` on.
fn unpack_row(src: &[u8], col_stride: usize, x0: usize, row: usize, drow: &mut [u8]) -> bool {
    let total = drow.len() / 2;
    let mut x = 0usize;
    while x < total {
        let sx = x0 + x;
        let take = (96 - sx % 96).min(total - x);
        let so = (sx / 96).saturating_mul(col_stride).saturating_add(row.saturating_mul(128));
        let Some(s) = src.get(so..so.saturating_add(128)) else { return false };
        let Some(d) = drow.get_mut(2 * x..2 * (x + take)) else { return false };
        let mut out = d.chunks_exact_mut(2);
        let mut skip = sx % 3;
        'row: for w in s.chunks_exact(4).skip(sx % 96 / 3) {
            let v = w.iter().rev().fold(0u32, |a, b| a << 8 | u32::from(*b));
            for k in skip..3 {
                let Some(o) = out.next() else { break 'row };
                let sample = (((v >> (10 * k)) & 0x3ff) as u16) << 6;
                o.copy_from_slice(&sample.to_le_bytes());
            }
            skip = 0;
        }
        x += take;
    }
    true
}

/// Column stride, luma rows of a column and bytes of the frame of `g` in the decoder's layout. Both depths have the same
/// columns, a 10-bit one is 96 samples wide instead of 128.
pub fn frame_layout(g: &Geom) -> (usize, usize, usize) {
    let (cs, hh, bytes) = sand_layout(g.w, g.h);
    (cs, hh, if g.ten { super::sand30::frame_bytes(g.w, g.h) } else { bytes })
}

/// SAND128 stripe stride of a `h`-line picture (luma + chroma rows per column) and the frame size.
pub fn sand_layout(w: u32, h: u32) -> (usize, usize, usize) {
    (super::sand::col_stride(h), super::sand::luma_rows(h) as usize, super::sand::frame_bytes(w, h))
}
