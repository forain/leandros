//! Stateless (request API, frame-based) front-end of the HEVC core: turns the V4L2
//! `V4L2_CID_STATELESS_HEVC_*` control payloads of one request plus the OUTPUT buffer (Annex-B slice NALs,
//! start codes included) into one hardware job on the shared polled core, and hands the decoded frame back
//! as `NV12_COL128` (SAND128) or de-SANDed linear NV12.
//!
//! References are looked up the way the uapi defines them: `dpb[i].timestamp` names the CAPTURE buffer that
//! holds the reference. The core always decodes into a per-CAPTURE-buffer shadow frame (physically
//! contiguous, below 4 GiB, with the motion-vector aux buffer), so references stay valid whatever the
//! CAPTURE format is, and the CAPTURE buffer receives a converted copy.
//!
//! With `FrameIn::cap_bufs` (`hevc.zerocopy=1`) an `NV12_COL128` frame is decoded straight into its CAPTURE
//! buffer, as Linux does, and later pictures read it there: no shadow frame, no copy. That needs a buffer
//! the core can reach with room for a guard behind the frame (`sizing::direct_guard`); any other buffer takes
//! the shadow path, and both kinds mix freely in one DPB. The guard lies in memory the client can map, so a
//! damaged one is no proof against the hardware: the frame fails and the session goes back to shadow frames,
//! whose private guards decide.
//!
//! Struct offsets are the Linux 6.12 uapi (`v4l2-controls.h`) on LP64.
use super::hw::{bring_up, upload_cmds, Core, DmaBuf, PicBufs, SerrorCheck};
use super::hw::RunError;
use super::job::{self, DpbEntry, Plan, Pps, Slice, ScalingMatrix, Sps};
use super::{sand, sand30, sizing};
use crate::kenv::hevc::{dcache_clean_inval, mm, sched, serial_debug};
use alloc::format;
use alloc::vec::Vec;
use spin::Mutex;

pub use super::api::{CapBuf, FrameIn, Out, DECODE_SIZE, PPS_SIZE, SCALING_SIZE, SLICE_SIZE, SPS_SIZE};
/// Everything below this physical address is reachable by the decoder.
const DMA_LIMIT: usize = 1 << 32;

fn le16(b: &[u8], o: usize) -> u32 { u16::from_le_bytes([b[o], b[o + 1]]) as u32 }
fn le32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }
fn le64(b: &[u8], o: usize) -> u64 { le32(b, o) as u64 | (le32(b, o + 4) as u64) << 32 }
fn s8(b: &[u8], o: usize) -> i32 { b[o] as i8 as i32 }

struct Hw {
    core: Core,
    serror: SerrorCheck,
    /// A timeout or overrun happened: the hardware may still write, so buffers are never freed.
    leak: bool,
    cmds: Option<DmaBuf>,
    pu: Option<DmaBuf>,
    coeff: Option<DmaBuf>,
}

/// 0 = not tried, 1 = up, 2 = failed.
static STATE: Mutex<u8> = Mutex::new(0);
static HW: sched::ksync::KMutex<Option<Hw>> = sched::ksync::KMutex::new(None);

/// Bring the core up once (first open of the node). Idempotent; false = no usable hardware.
pub fn init(serror: SerrorCheck) -> bool {
    let mut st = STATE.lock();
    if *st == 0 {
        match bring_up(serror) {
            Some(core) => { *HW.lock() = Some(Hw { core, serror, leak: false, cmds: None, pu: None, coeff: None }); *st = 1; }
            None => { serial_debug("[hevc] v4l2: hardware bring-up failed\n"); *st = 2; }
        }
    }
    *st == 1
}

/// Where the frame of one CAPTURE index lives.
#[derive(Default)]
struct Shadow {
    /// Private frame; `None` while only CAPTURE memory was used for this index.
    buf: Option<DmaBuf>,
    mv: Option<DmaBuf>,
    /// The frame is in the CAPTURE buffer at this address (0 = in `buf`).
    direct: usize,
}

/// Per-open decoder state: one frame record per CAPTURE buffer index.
#[derive(Default)]
pub struct Session {
    frames: Vec<Option<Shadow>>,
    /// Width, height and bytes of a frame (which differ between 8 and 10 bit).
    dims: (u32, u32, usize),
    /// A guard in a CAPTURE buffer was damaged: decode into private frames from now on.
    no_direct: bool,
}

impl Session {
    pub fn new() -> Session { Session::default() }
    /// Forget every buffer without freeing (the hardware may still be writing into them).
    pub fn leak(&mut self) {
        for s in self.frames.drain(..).flatten() { core::mem::forget(s); }
        self.dims = (0, 0, 0);
    }
    pub fn release(&mut self) {
        for s in self.frames.drain(..).flatten() { for b in [s.buf, s.mv].into_iter().flatten() { b.free(); } }
        self.dims = (0, 0, 0);
    }
    /// The record of `idx` with what decoding into it needs. `direct`: address of its CAPTURE buffer, 0 = a private frame.
    fn ensure(&mut self, idx: usize, w: u32, h: u32, fb: usize, mv: bool, direct: usize) -> bool {
        if self.dims != (w, h, fb) { self.release(); self.dims = (w, h, fb); }
        if self.frames.len() <= idx { self.frames.resize_with(idx + 1, || None); }
        let s = self.frames[idx].get_or_insert_with(Shadow::default);
        s.direct = direct;
        if direct == 0 && s.buf.is_none() {
            s.buf = DmaBuf::alloc_named(fb, DMA_LIMIT, "frame");
            if s.buf.is_none() { return false; }
        }
        if mv && s.mv.is_none() {
            s.mv = DmaBuf::alloc_named(sizing::colmv_picsize(w, h), DMA_LIMIT, "mv");
        }
        !mv || s.mv.is_some()
    }
    /// Address of the frame of CAPTURE index `idx`. `None`: nothing decoded there, or the CAPTURE buffer
    /// that held it is gone (a new REQBUFS, another imported dma-buf).
    fn frame_phys(&self, idx: usize, caps: &[CapBuf]) -> Option<usize> {
        let s = self.frames.get(idx)?.as_ref()?;
        if s.direct != 0 { return if caps.get(idx)?.phys == s.direct { Some(s.direct) } else { None }; }
        s.buf.as_ref().map(|b| b.phys)
    }
}

impl Drop for Session { fn drop(&mut self) { self.release(); } }

fn tile_bounds(pps: &[u8], flags: u64, ctb_w: u32, ctb_h: u32) -> Result<(Vec<u32>, Vec<u32>), &'static str> {
    if flags & (1 << 11) == 0 { return Ok(job::single_tile(ctb_w, ctb_h)); }
    let (nc, nr) = (pps[8] as usize + 1, pps[9] as usize + 1);
    if nc > 20 || nr > 22 || nc as u32 > ctb_w || nr as u32 > ctb_h { return Err("tile count"); }
    let bd = |n: usize, total: u32, base: usize, max: usize| -> Result<Vec<u32>, &'static str> {
        let mut v = alloc::vec![0u32];
        let mut acc = 0u32;
        for i in 0..n {
            if flags & (1 << 20) != 0 { acc = ((i as u32 + 1) * total) / n as u32; }
            else if i + 1 < n { if i >= max { return Err("tile table"); } acc += pps[base + i] as u32 + 1; }
            else { acc = total; }
            // The last tile takes what the others leave, which must be something.
            if acc > total || v.last().is_some_and(|&p| p >= acc) { return Err("tile sum"); }
            v.push(acc);
        }
        Ok(v)
    };
    Ok((bd(nc, ctb_w, 10, 20)?, bd(nr, ctb_h, 30, 22)?))
}

fn scaling_matrix(b: &[u8]) -> ScalingMatrix {
    let mut m = ScalingMatrix { l4: [[0; 16]; 6], l8: [[0; 64]; 6], l16: [[0; 64]; 6], dc16: [0; 6], l32: [[0; 64]; 6], dc32: [0; 6] };
    for i in 0..6 {
        m.l4[i].copy_from_slice(&b[i * 16..i * 16 + 16]);
        m.l8[i].copy_from_slice(&b[96 + i * 64..96 + i * 64 + 64]);
        m.l16[i].copy_from_slice(&b[480 + i * 64..480 + i * 64 + 64]);
    }
    for i in 0..2 { m.l32[i].copy_from_slice(&b[864 + i * 64..864 + i * 64 + 64]); }
    m.dc16.copy_from_slice(&b[992..998]);
    m.dc32[..2].copy_from_slice(&b[998..1000]);
    m
}

/// Length of the Annex-B start code at the head of `b` (0 when there is none).
fn start_code_len(b: &[u8]) -> usize {
    if b.starts_with(&[0, 0, 1]) { 3 } else if b.starts_with(&[0, 0, 0, 1]) { 4 } else { 0 }
}

/// Decode one frame into the session's shadow frame `f.cap_idx` and convert it into `out`.
pub fn decode(sess: &mut Session, f: &FrameIn, out: Out) -> Result<(), &'static str> {
    if f.sps.len() < SPS_SIZE || f.pps.len() < PPS_SIZE || f.dec.len() < DECODE_SIZE { return Err("control size"); }
    if f.slices.is_empty() || f.slices.len() % SLICE_SIZE != 0 { return Err("slice params size"); }
    let (sps, pps, dec) = (f.sps, f.pps, f.dec);
    let (w, h) = (le16(sps, 2), le16(sps, 4));
    // 8 or 10 bit, luma and chroma alike, into the CAPTURE format of that depth (Linux `hevc_d_try_ctrl`).
    let ten = sps[6] == 2;
    if (sps[6] != 0 && !ten) || sps[6] != sps[7] { return Err("bit depth not supported"); }
    if ten != f.sand30 { return Err("bit depth does not match the CAPTURE format"); }
    if w < 16 || h < 16 || w > 4096 || h > 4096 { return Err("size"); }
    let sf = le64(sps, 32);
    let pf = le64(pps, 56);
    // Without PCM FFmpeg (and Linux) leave the PCM fields wrapped (0xff, 0xff, 0xfd); the core ORs them into
    // its SPS word unconditionally, so a stream without PCM must present zeros as the stateful parser does.
    let pcm = sf & 0x10 != 0;
    let pcm_field = |i: usize| if pcm { sps[i] as u32 } else { 0 };
    let jsps = Sps {
        chroma_format_idc: sps[24] as u32, width: w, height: h,
        bit_depth_luma_minus8: sps[6] as u32, bit_depth_chroma_minus8: sps[7] as u32,
        log2_min_cb_minus3: sps[12] as u32, log2_diff_max_min_cb: sps[13] as u32,
        log2_min_tb_minus2: sps[14] as u32, log2_diff_max_min_tb: sps[15] as u32,
        max_th_depth_inter: sps[16] as u32, max_th_depth_intra: sps[17] as u32,
        pcm_bit_depth_luma_minus1: pcm_field(18), pcm_bit_depth_chroma_minus1: pcm_field(19),
        log2_min_pcm_cb_minus3: pcm_field(20), log2_diff_max_min_pcm_cb: pcm_field(21),
        max_sub_layers_minus1: sps[25] as u32, separate_colour_plane: sf & 1 != 0,
        amp: sf & 4 != 0, pcm: sf & 0x10 != 0, pcm_loop_filter_disabled: sf & 0x20 != 0,
        scaling_list_enabled: sf & 2 != 0, strong_intra_smoothing: sf & 0x100 != 0, temporal_mvp: sf & 0x80 != 0,
    };
    let log2_ctb = jsps.log2_min_cb_minus3 + 3 + jsps.log2_diff_max_min_cb;
    if !(4..=6).contains(&log2_ctb) { return Err("ctb size"); }
    let (ctb_w, ctb_h) = ((w + (1 << log2_ctb) - 1) >> log2_ctb, (h + (1 << log2_ctb) - 1) >> log2_ctb);
    let (col_bd, row_bd) = tile_bounds(pps, pf, ctb_w, ctb_h)?;
    let cu_qp_delta = pf & 0x40 != 0;
    let jpps = Pps {
        // Without cu_qp_delta the field says nothing (Linux clears it when the control is set).
        diff_cu_qp_delta_depth: if cu_qp_delta { pps[5] as u32 } else { 0 }, init_qp_minus26: s8(pps, 4), cb_qp_offset: s8(pps, 6), cr_qp_offset: s8(pps, 7),
        log2_parallel_merge_level_minus2: pps[54] as u32,
        cu_qp_delta, transquant_bypass: pf & 0x400 != 0, transform_skip: pf & 0x20 != 0,
        sign_data_hiding: pf & 4 != 0, constrained_intra_pred: pf & 0x10 != 0,
        weighted_pred: pf & 0x100 != 0, weighted_bipred: pf & 0x200 != 0,
        loop_filter_across_tiles: pf & 0x2000 != 0, entropy_coding_sync: pf & 0x1000 != 0,
        col_bd, row_bd,
    };
    // DPB: entry i names its CAPTURE buffer by timestamp.
    let n_dpb = dec[8] as usize;
    if n_dpb > 16 { return Err("dpb entries"); }
    let mut dpb = alloc::vec![DpbEntry::default(); 16];
    let mut dpb_cap: [Option<usize>; 16] = [None; 16];
    for i in 0..n_dpb {
        let e = 64 + 16 * i;
        dpb[i] = DpbEntry { poc: le32(dec, e + 12) as i32, long_term: dec[e + 8] & 1 != 0 };
        let ts = le64(dec, e);
        dpb_cap[i] = f.cap_ts.iter().enumerate().position(|(c, &t)| t == ts && c != f.cap_idx
            && sess.frame_phys(c, f.cap_bufs).is_some());
    }
    let need_mv = jsps.temporal_mvp;
    // Without a matrix the core would use the one an earlier picture left in it.
    if jsps.scaling_list_enabled && !f.scaling.is_some_and(|b| b.len() >= SCALING_SIZE) { return Err("no scaling matrix"); }
    // Slices: chunk i of `src` is [start code][NAL]; copy NALs 64-byte aligned into a DMA buffer.
    let ns = f.slices.len() / SLICE_SIZE;
    let col128 = matches!(out, Out::Col128(_));
    let mut chunks: Vec<(usize, usize, usize)> = Vec::new(); // (nal offset in src, nal len, start-code len)
    let mut off = 0usize;
    for i in 0..ns {
        let sl = &f.slices[i * SLICE_SIZE..(i + 1) * SLICE_SIZE];
        // `bit_size`: with NC12 capture the rpi-ffmpeg fork (and Linux rpivid) send the END offset of this slice from the
        // start of the first slice's start code (a cumulative size, `bit_size_is_offset`); other formats send the
        // slice's own size.
        let mut len = ((le32(sl, 0) as usize) + 7) / 8;
        if col128 { len = len.saturating_sub(off); }
        if len == 0 || off + len > f.src.len() { len = f.src.len().saturating_sub(off); }
        let sc = start_code_len(&f.src[off..off + len]);
        if len <= sc { return Err("empty slice"); }
        chunks.push((off + sc, len - sc, sc));
        off += len;
    }
    let mut total = 0usize;
    for c in &chunks { total += (c.1 + 63) & !63; }
    let mut guard = HW.lock();
    let hw = guard.as_mut().ok_or("no hardware")?;
    let mut src = DmaBuf::alloc_named(total + 64, DMA_LIMIT, "src").ok_or("out of DMA memory")?;
    let fb = if ten { sand30::frame_bytes(w, h) } else { sand::frame_bytes(w, h) };
    let cap = f.cap_bufs.get(f.cap_idx).copied().unwrap_or_default();
    let direct = if col128 && !sess.no_direct { sizing::direct_guard(cap.phys, cap.cap, fb, DMA_LIMIT) } else { None };
    if let Some(g) = direct {
        // The guard, and no dirty line of an earlier CPU write that could land on the hardware's output.
        let va = mm::phys_to_virt(cap.phys) as usize;
        sizing::fill_guard(unsafe { core::slice::from_raw_parts_mut((va + fb) as *mut u8, g) });
        dcache_clean_inval(va, fb + g);
    }
    let r = run(sess, hw, f, &jsps, &jpps, &dpb, &dpb_cap, need_mv, &chunks, &mut src, ns, col128, fb, direct.map_or(0, |_| cap.phys));
    if hw.leak {
        if !f.cap_bufs.is_empty() { f.keep.store(true, core::sync::atomic::Ordering::Release); }
        sess.leak();
        core::mem::forget(src);
    } else { src.free(); }
    r?;
    if let Some(g) = direct {
        let va = mm::phys_to_virt(cap.phys) as usize;
        dcache_clean_inval(va, fb + g);
        if !sizing::guard_intact(unsafe { core::slice::from_raw_parts((va + fb) as *const u8, g) }) {
            sess.no_direct = true;
            serial_debug("[hevc] v4l2: the guard behind a CAPTURE frame was overwritten; this session copies from now on\n");
            return Err("capture guard damaged");
        }
        return Ok(());
    }
    // Hand the frame back.
    let s = sess.frames[f.cap_idx].as_ref().and_then(|s| s.buf.as_ref()).ok_or("no frame")?;
    s.flush();
    match out {
        Out::Col128(dst) => {
            if dst.len() < fb { return Err("capture too small"); }
            dst[..fb].copy_from_slice(&s.bytes()[..fb]);
            // The GPU and the display read an exported buffer from memory, not from the CPU's caches.
            dcache_clean_inval(dst.as_ptr() as usize, fb);
        }
        Out::Nv12 { dst, bpl, uv_off } => {
            if !sand::sand8_to_nv12(s.bytes(), w, h, dst, bpl, uv_off) { return Err("capture too small"); }
            dcache_clean_inval(dst.as_ptr() as usize, dst.len());
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run(sess: &mut Session, hw: &mut Hw, f: &FrameIn, jsps: &Sps, jpps: &Pps, dpb: &[DpbEntry], dpb_cap: &[Option<usize>; 16],
       need_mv: bool, chunks: &[(usize, usize, usize)], src: &mut DmaBuf, ns: usize, col128: bool, fb: usize, direct: usize) -> Result<(), &'static str> {
    let (w, h) = (jsps.width, jsps.height);
    if !sess.ensure(f.cap_idx, w, h, fb, need_mv, direct) { return Err("out of DMA memory"); }
    let mut offs = Vec::new();
    let mut pos = 0usize;
    for c in chunks {
        offs.push(pos);
        src.bytes_mut()[pos..pos + c.1].copy_from_slice(&f.src[c.0..c.0 + c.1]);
        pos += (c.1 + 63) & !63;
    }
    src.flush();
    let mut jslices = Vec::new();
    let mut addrs = Vec::new();
    let mut nal_type = 0u32;
    let mut tid1 = 1u32;
    for i in 0..ns {
        let sl = &f.slices[i * SLICE_SIZE..(i + 1) * SLICE_SIZE];
        let fl = le64(sl, 272);
        let st = sl[14] as u32;
        if i == 0 { nal_type = sl[12] as u32; tid1 = sl[13] as u32; }
        // `data_byte_offset` counts from the start of the first slice's start code with NC12 capture.
        let dbo = (le32(sl, 4) as usize).checked_sub(if col128 { chunks[i].0 } else { chunks[i].2 }).ok_or("data offset")?;
        if dbo >= chunks[i].1 { return Err("data offset"); }
        let mut js = Slice {
            slice_type: st, segment_addr: le32(sl, 36),
            num_ref_idx_active_minus1: [sl[20] as u32, sl[21] as u32],
            five_minus_max_num_merge_cand: sl[23] as u32,
            qp_delta: s8(sl, 24), cb_qp_offset: s8(sl, 25), cr_qp_offset: s8(sl, 26),
            beta_offset_div2: s8(sl, 30), tc_offset_div2: s8(sl, 31),
            collocated_ref_idx: sl[22] as u32, poc: le32(sl, 16) as i32,
            cabac_init: fl & 0x10 != 0, sao_luma: fl & 1 != 0, sao_chroma: fl & 2 != 0, mvd_l1_zero: fl & 8 != 0,
            temporal_mvp: fl & 4 != 0, collocated_from_l0: fl & 0x20 != 0,
            deblocking_disabled: fl & 0x80 != 0, loop_filter_across_slices: fl & 0x100 != 0, dependent: fl & 0x200 != 0,
            data_byte_offset: dbo as u32, bit_size: (chunks[i].1 * 8) as u32,
            ..Default::default()
        };
        let nlists = match st { job::SLICE_I => 0, job::SLICE_P => 1, _ => 2 };
        for l in 0..nlists {
            for k in 0..(js.num_ref_idx_active_minus1[l] as usize + 1).min(16) {
                let idx = sl[40 + 16 * l + k] as usize;
                let Some(cap) = dpb_cap.get(idx).copied().flatten() else { return Err("missing reference") };
                // Its frame stays where it is; it only may lack a motion-vector buffer.
                let at = sess.frames.get(cap).and_then(|s| s.as_ref()).map_or(0, |s| s.direct);
                if !sess.ensure(cap, w, h, fb, need_mv, at) { return Err("out of DMA memory"); }
                js.ref_idx[l][k] = idx as u8;
            }
        }
        let p = 76;
        js.weights.luma_log2_denom = sl[p + 192] as u32;
        js.weights.delta_chroma_log2_denom = s8(sl, p + 193);
        for l in 0..2 { for k in 0..16 {
            js.weights.delta_luma_weight[l][k] = s8(sl, p + 96 * l + k);
            js.weights.luma_offset[l][k] = s8(sl, p + 96 * l + 16 + k);
            for c in 0..2 {
                js.weights.delta_chroma_weight[l][k][c] = s8(sl, p + 96 * l + 32 + 2 * k + c);
                js.weights.chroma_offset[l][k][c] = s8(sl, p + 96 * l + 64 + 2 * k + c);
            }
        } }
        jslices.push(js);
        addrs.push((src.phys + offs[i]) as u64);
    }
    let sm = if jsps.scaling_list_enabled { f.scaling.filter(|b| b.len() >= SCALING_SIZE).map(scaling_matrix) } else { None };
    let plan: Plan = job::build_plan(jsps, jpps, dpb, sm.as_ref(), &jslices, &addrs, nal_type, tid1).map_err(|e| {
        serial_debug(&format!("[hevc] v4l2: build_plan {:?}\n", e));
        "build_plan"
    })?;
    // Sized by the CAPTURE width, which is whole columns of 96 samples in 10 bit.
    let (pu_need, co_need) = sizing::pu_coeff_sizes(if f.sand30 { sand30::linux_width(w) } else { w }, h);
    let cmd_need = plan.cmds.len() * core::mem::size_of::<job::RpiCmd>() + 4096;
    if !grow(&mut hw.pu, pu_need, "pu") || !grow(&mut hw.coeff, co_need, "coeff") || !grow(&mut hw.cmds, cmd_need, "cmds") {
        return Err("out of DMA memory");
    }
    let cmds = hw.cmds.as_mut().ok_or("no cmd buffer")?;
    if !upload_cmds(cmds, &plan.cmds) { return Err("command list too large"); }
    // A column has the same rows and bytes in both depths; only its width in samples differs.
    let cs = sand::col_stride(h) as u32;
    let hh = sand::luma_rows(h) as u64;
    let cur = sess.frames[f.cap_idx].as_ref().ok_or("no frame")?;
    let cur_y = sess.frame_phys(f.cap_idx, f.cap_bufs).ok_or("no frame")? as u64;
    let cur_mv = cur.mv.as_ref().map_or(0, |m| m.phys as u64);
    let mut refs = [(cur_y, cur_y + hh * 128); 16];
    for (i, c) in dpb_cap.iter().enumerate() {
        if let Some(p) = c.and_then(|c| sess.frame_phys(c, f.cap_bufs)) { refs[i] = (p as u64, p as u64 + hh * 128); }
    }
    let col = plan.dpbno_col.and_then(|d| dpb_cap.get(d).copied().flatten()).and_then(|c| sess.frames.get(c)).and_then(|s| s.as_ref())
        .and_then(|s| s.mv.as_ref()).map_or(0, |m| m.phys as u64);
    if plan.dpbno_col.is_some() && col == 0 { return Err("no motion vectors of the collocated picture"); }
    for attempt in 0..8 {
        let extra: Vec<&DmaBuf> = [cur.buf.as_ref(), cur.mv.as_ref()].into_iter().flatten().collect();
        let bufs = PicBufs {
            cmds: hw.cmds.as_ref().ok_or("no cmd buffer")?, pu: hw.pu.as_ref().ok_or("no pu buffer")?, coeff: hw.coeff.as_ref().ok_or("no coeff buffer")?,
            out_y: cur_y, out_c: cur_y + hh * 128, luma_stride: cs, chroma_stride: cs,
            refs, mv_base: if plan.mk_aux { cur_mv } else { 0 }, col_base: col, colmv_stride: sizing::colmv_stride(w) as u32,
            extra: &extra,
        };
        match hw.core.run(&plan, &bufs, hw.serror) {
            Ok(()) => return Ok(()),
            Err(RunError::Exhausted { pu, coeff }) if attempt < 7 => {
                // As Linux: grow the exhausted stream(s) one step and run phase 1 again.
                drop(extra);
                let (np, nc) = (hw.pu.as_ref().map_or(0, |b| sizing::next_size(b.len)), hw.coeff.as_ref().map_or(0, |b| sizing::next_size(b.len)));
                let ok = (!pu || (np <= sizing::SCRATCH_MAX && grow(&mut hw.pu, np, "pu")))
                    && (!coeff || (nc <= sizing::SCRATCH_MAX && grow(&mut hw.coeff, nc, "coeff")));
                if !ok { return Err("scratch limit reached"); }
            }
            Err(e) => {
                serial_debug(&format!("[hevc] v4l2: run failed {:?} (cmds={} slices={} poc={})\n", e, plan.cmds.len(), jslices.len(), plan.currpoc));
                if matches!(e, RunError::Phase1Timeout(_) | RunError::Phase2Timeout(_) | RunError::Overrun(_)) { hw.leak = true; }
                return Err("hardware run failed");
            }
        }
    }
    Err("hardware run failed")
}

/// Make `slot` at least `need` bytes (replacing it; contents are scratch).
fn grow(slot: &mut Option<DmaBuf>, need: usize, name: &'static str) -> bool {
    if slot.as_ref().map_or(false, |b| b.len >= need) { return true; }
    let Some(nb) = DmaBuf::alloc_named(need, DMA_LIMIT, name) else { return false };
    if let Some(old) = slot.replace(nb) { old.free(); }
    true
}
