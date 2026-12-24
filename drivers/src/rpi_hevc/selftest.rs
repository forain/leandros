//! `hevc.test=<intra|ipp|bpyr|all>`: in-kernel decode of embedded x265 clips through hevcparse,
//! the job builder and the hardware core, comparing per-frame Adler-32 of the de-SANDed NV12
//! output with FFmpeg software decode (`framecrc`, files `testdata/*.crc`). Logs `[hevc] test ...`.
use super::hw::{upload_cmds, Core, DmaBuf, PicBufs, RunError, SerrorCheck};
use super::sizing;
use super::job::{self, DpbEntry, Plan, Pps as JPps, Slice as JSlice, Sps as JSps};
use crate::kenv::hevc::serial_debug;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use hevcparse::dpb::NO_SLOT;
use hevcparse::nal::{split_annexb, unescape_with_positions, rbsp_to_escaped};
use hevcparse::{NalEvent, Sequencer, SliceType};
use spin::Mutex;

/// Everything below this physical address is reachable by the decoder (set from the IOMMU probe).
pub const DMA_LIMIT: usize = 1 << 32;

static SEQ: Mutex<Sequencer> = Mutex::new(Sequencer::new());

struct Clip { name: &'static str, data: &'static [u8], crc: &'static str, stress: bool }
macro_rules! clip {
    ($n:literal) => { Clip { name: $n, data: include_bytes!(concat!("testdata/", $n, ".hevc")), crc: include_str!(concat!("testdata/", $n, ".crc")), stress: false } };
    (stress $n:literal) => { Clip { name: $n, data: include_bytes!(concat!("testdata/stress/", $n, ".hevc")), crc: include_str!(concat!("testdata/stress/", $n, ".crc")), stress: true } };
}
/// `hevc.test=all` runs the first three; `stress` the 1080p/2160p x265 clips (ctb 16/32/64, one
/// high-bitrate); `full` both; or a clip name.
/// The stress clips (3.3 MiB) are only embedded with the `rpi-hevc-stress` feature (on for CONFIG_RPI_HEVC=y,
/// off in the loadable module).
#[cfg(feature = "rpi-hevc-stress")]
const CLIPS: [Clip; 9] = [
    clip!("intra"), clip!("ipp"), clip!("bpyr"),
    clip!(stress "s1080c64"), clip!(stress "s1080c32"), clip!(stress "s1080c16"), clip!(stress "s1080hi"),
    clip!(stress "s2160c64"), clip!(stress "s2160c32"),
];
#[cfg(not(feature = "rpi-hevc-stress"))]
const CLIPS: [Clip; 3] = [clip!("intra"), clip!("ipp"), clip!("bpyr")];

pub fn adler32(parts: &[&[u8]]) -> u32 {
    let (mut a, mut b) = (0u32, 0u32); // FFmpeg av_adler32_update(0, ..)
    for p in parts { for &x in *p { a = (a + x as u32) % 65521; b = (b + a) % 65521; } }
    (b << 16) | a
}

fn expected(crc: &str) -> Vec<u32> {
    crc.lines().filter(|l| !l.starts_with('#')).filter_map(|l| l.rsplit("0x").next().and_then(|h| u32::from_str_radix(h.trim(), 16).ok())).collect()
}

struct Frame { buf: DmaBuf, mv: Option<DmaBuf> }

struct Ctx<'a> {
    core: &'a Core,
    serror: SerrorCheck,
    frames: Vec<Option<Frame>>,
    cmds: DmaBuf,
    pu: DmaBuf,
    coeff: DmaBuf,
    /// The hardware may still own the buffers (timeout/overrun): never hand them back to the allocator.
    leak: bool,
    exhausted: u32,
    pending: Vec<(Vec<u8>, hevcparse::SliceHeader, hevcparse::dpb::RefLists)>,
    pic_slot: u8,
    expect: Vec<u32>,
    out_n: usize,
    ok: usize,
    bad: usize,
    w: u32,
    h: u32,
    err: bool,
    /// A job timed out but ended late, and the decoder goes on (`hevc.reset`).
    ended_late: bool,
}

fn align(x: u32, a: u32) -> u32 { (x + a - 1) / a * a }

impl<'a> Ctx<'a> {
    fn col_stride(&self) -> u32 { sizing::sand_col_stride(self.h) as u32 }
    fn frame_bytes(&self) -> usize { sizing::sand_frame_bytes(self.w, self.h) }

    /// Make `slot` at least `need` bytes (never shrinks); the hardware is idle here.
    fn grow(slot: &mut DmaBuf, need: usize, name: &'static str) -> bool {
        if slot.len >= need { return true; }
        let Some(nb) = DmaBuf::alloc_named(need, DMA_LIMIT, name) else { return false };
        core::mem::replace(slot, nb).free();
        true
    }

    fn ensure_frame(&mut self, slot: usize, mv: bool) -> bool {
        if self.frames.len() <= slot { self.frames.resize_with(slot + 1, || None); }
        if self.frames[slot].is_none() {
            let Some(buf) = DmaBuf::alloc_named(self.frame_bytes(), DMA_LIMIT, "frame") else { return false };
            self.frames[slot] = Some(Frame { buf, mv: None });
        }
        if mv {
            let sz = job::sizing_colmv(self.w, self.h);
            if let Some(f) = self.frames[slot].as_mut() {
                if f.mv.is_none() { f.mv = DmaBuf::alloc_named(sz, DMA_LIMIT, "mv"); }
                return f.mv.is_some();
            }
        }
        true
    }

    /// Decode the pending picture (all slices of one picture).
    fn decode_pending(&mut self, seq: &Sequencer) {
        if self.pending.is_empty() || self.err { self.pending.clear(); return; }
        let pending = core::mem::take(&mut self.pending);
        let slot = self.pic_slot as usize;
        let hdr0 = pending[0].1;
        let Some(pps) = seq.ps.pps(hdr0.pps_id) else { self.err = true; return };
        let Some(sps) = seq.ps.sps(pps.sps_id) else { self.err = true; return };
        self.w = sps.width; self.h = sps.height;
        let log2_ctb = sps.log2_ctb as u32;
        let jsps = JSps {
            chroma_format_idc: sps.chroma_format_idc as u32, width: sps.width, height: sps.height,
            bit_depth_luma_minus8: sps.bit_depth_luma as u32 - 8, bit_depth_chroma_minus8: sps.bit_depth_chroma as u32 - 8,
            log2_min_cb_minus3: sps.log2_min_cb as u32 - 3, log2_diff_max_min_cb: log2_ctb - sps.log2_min_cb as u32,
            log2_min_tb_minus2: sps.log2_min_tb as u32 - 2, log2_diff_max_min_tb: (sps.log2_max_tb - sps.log2_min_tb) as u32,
            max_th_depth_inter: sps.max_transform_hierarchy_depth_inter as u32, max_th_depth_intra: sps.max_transform_hierarchy_depth_intra as u32,
            pcm_bit_depth_luma_minus1: (sps.pcm_bit_depth_luma as u32).saturating_sub(1),
            pcm_bit_depth_chroma_minus1: (sps.pcm_bit_depth_chroma as u32).saturating_sub(1),
            log2_min_pcm_cb_minus3: (sps.log2_min_pcm_cb as u32).saturating_sub(3),
            log2_diff_max_min_pcm_cb: (sps.log2_max_pcm_cb as u32).saturating_sub(sps.log2_min_pcm_cb as u32),
            max_sub_layers_minus1: sps.max_sub_layers_minus1 as u32, separate_colour_plane: sps.separate_colour_plane,
            amp: sps.amp_enabled, pcm: sps.pcm_enabled, pcm_loop_filter_disabled: sps.pcm_loop_filter_disabled,
            scaling_list_enabled: sps.scaling_list_enabled, strong_intra_smoothing: sps.strong_intra_smoothing,
            temporal_mvp: sps.temporal_mvp_enabled,
        };
        if sps.scaling_list_enabled { serial_debug("[hevc] test: scaling lists not supported by the self-test\n"); self.err = true; return; }
        let Ok(tb) = pps.tile_bounds(sps) else { self.err = true; return };
        let jpps = JPps {
            diff_cu_qp_delta_depth: pps.diff_cu_qp_delta_depth as u32, init_qp_minus26: pps.init_qp_minus26,
            cb_qp_offset: pps.cb_qp_offset as i32, cr_qp_offset: pps.cr_qp_offset as i32,
            log2_parallel_merge_level_minus2: (pps.log2_parallel_merge_level as u32).saturating_sub(2),
            cu_qp_delta: pps.cu_qp_delta_enabled, transquant_bypass: pps.transquant_bypass_enabled,
            transform_skip: pps.transform_skip_enabled, sign_data_hiding: pps.sign_data_hiding,
            constrained_intra_pred: pps.constrained_intra_pred, weighted_pred: pps.weighted_pred, weighted_bipred: pps.weighted_bipred,
            loop_filter_across_tiles: pps.loop_filter_across_tiles, entropy_coding_sync: pps.entropy_coding_sync_enabled,
            col_bd: tb.col_bd.iter().take(tb.num_cols + 1).copied().collect(),
            row_bd: tb.row_bd.iter().take(tb.num_rows + 1).copied().collect(),
        };
        // DPB view indexed by slot.
        let mut dpb = alloc::vec![DpbEntry::default(); 17];
        for f in seq.dpb.frames().iter().enumerate() {
            if let Some(e) = dpb.get_mut(f.0) { *e = DpbEntry { poc: f.1.poc, long_term: matches!(f.1.mark, hevcparse::RefMark::LongTerm) }; }
        }
        // Source buffer: every slice NAL at a 64-byte aligned offset.
        let mut total = 0usize;
        let mut offs = Vec::new();
        for p in &pending { offs.push(total); total += (p.0.len() + 63) & !63; }
        let Some(mut src) = DmaBuf::alloc(total + 64, DMA_LIMIT) else { self.err = true; return };
        let mut jslices = Vec::new();
        let mut addrs = Vec::new();
        let mut need_mv = sps.temporal_mvp_enabled;
        for (i, (nal, hdr, lists)) in pending.iter().enumerate() {
            src.bytes_mut()[offs[i]..offs[i] + nal.len()].copy_from_slice(nal);
            // escaped offset of the slice data inside the NAL
            let mut scratch = alloc::vec![0u8; nal.len()];
            let mut pos = alloc::vec![0u32; nal.len() / 3 + 2];
            let esc_data = match unescape_with_positions(&nal[2..], &mut scratch, &mut pos) {
                Ok((_, np)) => 2 + rbsp_to_escaped(&pos[..np.min(pos.len())], hdr.data_offset),
                Err(_) => { self.err = true; return }
            };
            let mut js = JSlice {
                slice_type: match hdr.slice_type { SliceType::B => 0, SliceType::P => 1, SliceType::I => 2 },
                segment_addr: hdr.slice_segment_address,
                num_ref_idx_active_minus1: [hdr.num_ref_idx_active[0].saturating_sub(1) as u32, hdr.num_ref_idx_active[1].saturating_sub(1) as u32],
                five_minus_max_num_merge_cand: 5u32.saturating_sub(hdr.max_num_merge_cand as u32),
                qp_delta: hdr.qp_delta, cb_qp_offset: hdr.cb_qp_offset, cr_qp_offset: hdr.cr_qp_offset,
                beta_offset_div2: hdr.beta_offset_div2 as i32, tc_offset_div2: hdr.tc_offset_div2 as i32,
                collocated_ref_idx: hdr.collocated_ref_idx as u32, poc: seq.dpb.frames().get(slot).map_or(0, |f| f.poc),
                cabac_init: hdr.cabac_init, sao_luma: hdr.sao_luma, sao_chroma: hdr.sao_chroma, mvd_l1_zero: hdr.mvd_l1_zero,
                temporal_mvp: hdr.temporal_mvp_enabled, collocated_from_l0: hdr.collocated_from_l0,
                deblocking_disabled: hdr.deblocking_filter_disabled, loop_filter_across_slices: hdr.loop_filter_across_slices,
                dependent: hdr.dependent_slice_segment, data_byte_offset: esc_data as u32, bit_size: (nal.len() * 8) as u32,
                ..Default::default()
            };
            for l in 0..2usize {
                for k in 0..lists.len[l] as usize {
                    let e = lists.list[l][k];
                    if e.slot == NO_SLOT || e.slot >= 16 { self.err = true; return; }
                    js.ref_idx[l][k] = e.slot;
                    if !self.ensure_frame(e.slot as usize, need_mv) { self.err = true; return; }
                }
            }
            if let Some(w) = &hdr.pred_weight {
                let ld = w.luma_log2_denom as i32;
                js.weights.luma_log2_denom = w.luma_log2_denom as u32;
                js.weights.delta_chroma_log2_denom = w.chroma_log2_denom as i32 - ld;
                for l in 0..2 { for k in 0..16 {
                    js.weights.delta_luma_weight[l][k] = w.luma_weight[l][k] as i32 - (1 << ld);
                    js.weights.luma_offset[l][k] = w.luma_offset[l][k] as i32;
                    for c in 0..2 {
                        js.weights.delta_chroma_weight[l][k][c] = w.chroma_weight[l][k][c] as i32 - (1 << w.chroma_log2_denom);
                        js.weights.chroma_offset[l][k][c] = w.chroma_offset[l][k][c] as i32;
                    }
                } }
            }
            jslices.push(js);
            addrs.push((src.phys + offs[i]) as u64);
        }
        src.flush();
        need_mv = need_mv && jslices.iter().any(|s| s.slice_type != 2) || sps.temporal_mvp_enabled;
        if !self.ensure_frame(slot, need_mv) { self.err = true; return; }
        let h0 = &pending[0].1;
        let plan: Plan = match job::build_plan(&jsps, &jpps, &dpb, None, &jslices, &addrs, h0.nal_type as u32, h0.temporal_id as u32 + 1) {
            Ok(p) => p,
            Err(e) => { serial_debug(&format!("[hevc] test: build_plan {:?}\n", e)); self.err = true; return; }
        };
        let (pu_need, co_need) = sizing::pu_coeff_sizes(self.w, self.h);
        let cmd_need = plan.cmds.len() * core::mem::size_of::<job::RpiCmd>() + 4096;
        if !Self::grow(&mut self.pu, pu_need, "pu") || !Self::grow(&mut self.coeff, co_need, "coeff") || !Self::grow(&mut self.cmds, cmd_need, "cmds")
            || !upload_cmds(&mut self.cmds, &plan.cmds) { serial_debug("[hevc] test: scratch alloc failed\n"); self.err = true; return; }
        let cs = self.col_stride();
        let hh = align(self.h, 64);
        let cur = self.frames[slot].as_ref().map(|f| (f.buf.phys as u64, f.mv.as_ref().map_or(0, |m| m.phys as u64))).unwrap_or((0, 0));
        let mut refs = [(cur.0, cur.0 + hh as u64 * 128); 16];
        for (i, f) in self.frames.iter().enumerate().take(16) {
            if let Some(f) = f { refs[i] = (f.buf.phys as u64, f.buf.phys as u64 + hh as u64 * 128); }
        }
        let col = plan.dpbno_col.and_then(|s| self.frames.get(s)).and_then(|f| f.as_ref()).and_then(|f| f.mv.as_ref()).map_or(0, |m| m.phys as u64);
        for attempt in 0..8 {
            let mut extra: Vec<&DmaBuf> = Vec::new();
            if let Some(f) = self.frames[slot].as_ref() { extra.push(&f.buf); if let Some(m) = f.mv.as_ref() { extra.push(m); } }
            let bufs = PicBufs {
                cmds: &self.cmds, pu: &self.pu, coeff: &self.coeff,
                out_y: cur.0, out_c: cur.0 + hh as u64 * 128, luma_stride: cs, chroma_stride: cs,
                refs, mv_base: if plan.mk_aux { cur.1 } else { 0 }, col_base: col, colmv_stride: sizing::colmv_stride(self.w) as u32,
                extra: &extra, direct_len: 0, direct_guard: 0,
            };
            match self.core.run(&plan, &bufs, self.serror) {
                Ok(()) => break,
                Err(RunError::Exhausted { pu, coeff }) if attempt < 7 => {
                    // As Linux: grow the exhausted stream(s) one step and run phase 1 again.
                    self.exhausted += 1;
                    let (np, nc) = (sizing::next_size(self.pu.len), sizing::next_size(self.coeff.len));
                    let ok = (!pu || (np <= sizing::SCRATCH_MAX && Self::grow(&mut self.pu, np, "pu")))
                        && (!coeff || (nc <= sizing::SCRATCH_MAX && Self::grow(&mut self.coeff, nc, "coeff")));
                    if !ok { serial_debug("[hevc] test: scratch limit reached\n"); self.err = true; break; }
                }
                Err(e) => {
                    serial_debug(&format!("[hevc] test: run failed {:?} (cmds={} slices={} poc={})\n", e, plan.cmds.len(), jslices.len(), plan.currpoc));
                    if matches!(e, RunError::Phase1Timeout(_) | RunError::Phase2Timeout(_) | RunError::Overrun(_)) { self.leak = true; }
                    if matches!(e, RunError::TimedOut(..)) { self.ended_late = true; }
                    self.err = true;
                    break;
                }
            }
        }
        if self.leak { core::mem::forget(src); return; }
        src.free();
    }

    fn emit(&mut self, slot: usize, poc: i32) {
        let Some(f) = self.frames.get(slot).and_then(|f| f.as_ref()) else { return };
        f.buf.flush();
        let (w, h) = (self.w as usize, self.h as usize);
        let hh = align(self.h, 64) as usize;
        let cs = self.col_stride() as usize;
        let b = f.buf.bytes();
        let mut y = Vec::with_capacity(w * h);
        for r in 0..h { for x in 0..w { y.push(b[(x / 128) * cs + r * 128 + x % 128]); } }
        let mut uv = Vec::with_capacity(w * h / 2);
        for r in 0..h / 2 { for x in 0..w { uv.push(b[(x / 128) * cs + (hh + r) * 128 + x % 128]); } }
        let a = adler32(&[&y, &uv]);
        let exp = self.expect.get(self.out_n).copied();
        let good = exp == Some(a);
        if good { self.ok += 1 } else { self.bad += 1 }
        serial_debug(&format!("[hevc] test frame {} poc={} adler=0x{:08x} exp={} {}\n", self.out_n, poc, a,
            exp.map_or(String::from("-"), |e| format!("0x{:08x}", e)), if good { "OK" } else { "MISMATCH" }));
        self.out_n += 1;
    }
}

/// (good frames, bad ones, a job of the clip timed out and ended late)
fn run_clip(core: &Core, serror: SerrorCheck, clip: &Clip) -> (usize, usize, bool) {
    let (Some(cmds), Some(pu), Some(coeff)) = (DmaBuf::alloc_named(1 << 20, DMA_LIMIT, "cmds"), DmaBuf::alloc_named(1 << 16, DMA_LIMIT, "pu"), DmaBuf::alloc_named(1 << 16, DMA_LIMIT, "coeff"))
    else { serial_debug("[hevc] test: out of DMA memory\n"); return (0, 1, false) };
    let mut c = Ctx { core, serror, frames: Vec::new(), cmds, pu, coeff, leak: false, exhausted: 0, pending: Vec::new(), pic_slot: 0, expect: expected(clip.crc),
        out_n: 0, ok: 0, bad: 0, w: 0, h: 0, err: false, ended_late: false };
    let mut seq = SEQ.lock();
    seq.reset();
    let mut scratch = alloc::vec![0u8; 65536];
    for nal in split_annexb(clip.data) {
        let is_first = nal.len() > 2 && (nal[0] >> 1) & 0x3f < 32 && nal[2] & 0x80 != 0;
        if is_first { c.decode_pending(&seq); }
        match seq.feed(nal, &mut scratch) {
            Ok(NalEvent::Slice(ev)) => {
                if let Some(s) = ev.start { c.pic_slot = s.slot; }
                c.pending.push((nal.to_vec(), ev.hdr, ev.lists));
            }
            Ok(_) => {}
            Err(e) => { serial_debug(&format!("[hevc] test: parse error {:?}\n", e)); c.err = true; }
        }
        // Frames released by start_picture were decoded earlier (pending flushed before feed).
        while let Some(o) = seq.dpb.pop_output() { if c.err { break } c.emit(o.slot as usize, o.poc); }
    }
    c.decode_pending(&seq);
    let _ = seq.finish();
    while let Some(o) = seq.dpb.pop_output() { if c.err { break } c.emit(o.slot as usize, o.poc); }
    let r = (c.ok, c.bad + if c.err { 1 } else { 0 }, c.ended_late);
    serial_debug(&format!("[hevc] test clip={} {}x{} frames_ok={} bad={} out={}/{} err={} exhausted_retries={} pu={} coeff={} guard_hit={}\n", clip.name, c.w, c.h,
        c.ok, c.bad, c.out_n, c.expect.len(), c.err as u8, c.exhausted, c.pu.len, c.coeff.len, super::hw::disabled() as u8));
    if c.leak {
        for f in c.frames.drain(..).flatten() { core::mem::forget(f); }
        core::mem::forget(c);
    } else {
        for f in c.frames.drain(..).flatten() { f.buf.free(); if let Some(m) = f.mv { m.free(); } }
        c.cmds.free(); c.pu.free(); c.coeff.free();
    }
    r
}

pub fn run(which: &str, serror: SerrorCheck) {
    let Some(core) = Core::map() else { serial_debug("[hevc] test: map failed\n"); return };
    core.reset_irq();
    #[cfg(not(feature = "rpi-hevc-stress"))]
    if matches!(which, "stress" | "full") {
        serial_debug("[hevc] test: stress clips not built in\n");
        if which == "stress" { return; }
    }
    let (mut good, mut timeouts) = (0, 0);
    for clip in CLIPS.iter() {
        let sel = match which { "all" | "1" => !clip.stress, "stress" => clip.stress, "full" => true, n => n == clip.name };
        if !sel { continue; }
        let (ok, bad, ended_late) = run_clip(&core, serror, clip);
        if bad == 0 { good += 1; continue; }
        if !sizing::test_goes_on(bad, ended_late) { serial_debug(&format!("[hevc] test stopped after {} (ok={} bad={})\n", clip.name, ok, bad)); return; }
        serial_debug(&format!("[hevc] test clip={} had a timeout, the next ones must match\n", clip.name));
        timeouts += 1;
    }
    serial_debug(&format!("[hevc] test done: {} clips match, {} had a timeout\n", good, timeouts));
}
