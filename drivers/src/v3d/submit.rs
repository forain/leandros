//! V3D SUBMIT_CL front end (openbugs #98 phase C): ioctl argument parsing, the MULTI_SYNC
//! extension, and (under `aarch64 + rpi5`) the kernel glue around `queue::ClQueue`: the queue lock,
//! interrupt/tick servicing (IRQ or polled mode), the overflow chunk pool, BO reference release
//! and the boot self-test (a render-only RCL that clears a 64x64 RGBA8 frame, checked by CRC).
//!
//! The parsing half is pure and host-tested (`drivers/v3d-tests`).
use alloc::vec::Vec;

pub const SUBMIT_CL_FLUSH_CACHE: u32 = 0x01;
pub const SUBMIT_EXTENSION: u32 = 0x02;
pub const EXT_ID_MULTI_SYNC: u32 = 1;
/// `DRM_V3D_EXT_ID_CPU_INDIRECT_CSD` .. `DRM_V3D_EXT_ID_CPU_COPY_PERFORMANCE_QUERY`.
pub const EXT_ID_CPU_FIRST: u32 = 2;
pub const EXT_ID_CPU_LAST: u32 = 7;
/// `drm_v3d_queue` values used as MULTI_SYNC `wait_stage`.
pub const QUEUE_BIN: u32 = 0;
pub const QUEUE_RENDER: u32 = 1;
pub const QUEUE_TFU: u32 = 2;
pub const QUEUE_CSD: u32 = 3;
pub const QUEUE_CACHE_CLEAN: u32 = 4;
pub const QUEUE_CPU: u32 = 5;
pub const MAX_SYNCS: u32 = 256;
pub const MAX_EXTENSIONS: usize = 8;
pub const SUBMIT_CL_SIZE: usize = 72;
pub const SUBMIT_TFU_SIZE: usize = 88;
pub const SUBMIT_CSD_SIZE: usize = 88;
pub const MULTI_SYNC_SIZE: usize = 48;
pub const SEM_SIZE: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitError {
    /// EINVAL
    Inval,
    /// EFAULT (unreadable user memory)
    Fault,
}

fn u32_at(b: &[u8], o: usize) -> u32 { u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }
fn u64_at(b: &[u8], o: usize) -> u64 { u32_at(b, o) as u64 | (u32_at(b, o + 4) as u64) << 32 }

/// `struct drm_v3d_submit_cl` (72 bytes).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClArgs {
    pub bcl_start: u32,
    pub bcl_end: u32,
    pub rcl_start: u32,
    pub rcl_end: u32,
    pub in_sync_bcl: u32,
    pub in_sync_rcl: u32,
    pub out_sync: u32,
    pub qma: u32,
    pub qms: u32,
    pub qts: u32,
    pub bo_handles: u64,
    pub bo_handle_count: u32,
    pub flags: u32,
    pub perfmon_id: u32,
    pub pad: u32,
    pub extensions: u64,
}

impl ClArgs {
    pub fn parse(b: &[u8; SUBMIT_CL_SIZE]) -> Self {
        ClArgs {
            bcl_start: u32_at(b, 0), bcl_end: u32_at(b, 4), rcl_start: u32_at(b, 8), rcl_end: u32_at(b, 12),
            in_sync_bcl: u32_at(b, 16), in_sync_rcl: u32_at(b, 20), out_sync: u32_at(b, 24),
            qma: u32_at(b, 28), qms: u32_at(b, 32), qts: u32_at(b, 36),
            bo_handles: u64_at(b, 40), bo_handle_count: u32_at(b, 48), flags: u32_at(b, 52),
            perfmon_id: u32_at(b, 56), pad: u32_at(b, 60), extensions: u64_at(b, 64),
        }
    }

    /// The checks that do not need any handle lookup.
    pub fn validate(&self) -> Result<(), SubmitError> {
        if self.pad != 0 { return Err(SubmitError::Inval); }
        if self.flags & !(SUBMIT_CL_FLUSH_CACHE | SUBMIT_EXTENSION) != 0 { return Err(SubmitError::Inval); }
        if (self.flags & SUBMIT_EXTENSION != 0) != (self.extensions != 0) { return Err(SubmitError::Inval); }
        if self.bcl_end < self.bcl_start || self.rcl_end < self.rcl_start { return Err(SubmitError::Inval); }
        if self.rcl_start == self.rcl_end { return Err(SubmitError::Inval); }
        Ok(())
    }
}

/// Which syncobjs gate which part of the job, and which ones receive its fence.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SyncPlan {
    pub bin_in: Vec<u32>,
    pub render_in: Vec<u32>,
    pub out: Vec<u32>,
    pub multisync: bool,
}

/// Walks the extension chain and builds the sync plan. `read(user_addr, buf)` copies user memory
/// (false = fault). Without MULTI_SYNC the legacy `in_sync_bcl/rcl` and `out_sync` fields apply;
/// with it they are ignored (Linux `v3d_submit.c`). In-syncs attach to the stage named by
/// `wait_stage`; out-syncs all receive the (single) job fence. Binary syncobjs only.
pub fn plan_syncs(a: &ClArgs, read: &mut dyn FnMut(u64, &mut [u8]) -> bool) -> Result<SyncPlan, SubmitError> {
    let mut plan = SyncPlan::default();
    let ext = if a.flags & SUBMIT_EXTENSION != 0 { a.extensions } else { 0 };
    if let Some((ins, outs, stage)) = walk_multisync(ext, read, false)? {
        plan.out = outs;
        match stage {
            QUEUE_BIN => plan.bin_in = ins,
            QUEUE_RENDER => plan.render_in = ins,
            // A stage this submission has no job for: Linux attaches nothing; gate the whole
            // job instead, which can only be stricter.
            _ => plan.bin_in = ins,
        }
        plan.multisync = true;
    } else {
        if a.in_sync_bcl != 0 { plan.bin_in.push(a.in_sync_bcl); }
        if a.in_sync_rcl != 0 { plan.render_in.push(a.in_sync_rcl); }
        if a.out_sync != 0 { plan.out.push(a.out_sync); }
    }
    Ok(plan)
}

/// TFU / CSD: one job (CSD's clean is part of it), so every in-sync gates the whole job,
/// whatever `wait_stage` says (stricter than Linux for a CACHE_CLEAN stage, never looser).
/// Without MULTI_SYNC the legacy single `in_sync` / `out_sync` apply.
pub fn plan_syncs_single(flags: u32, extensions: u64, in_sync: u32, out_sync: u32,
                         read: &mut dyn FnMut(u64, &mut [u8]) -> bool) -> Result<SyncPlan, SubmitError> {
    let mut plan = SyncPlan::default();
    let ext = if flags & SUBMIT_EXTENSION != 0 { extensions } else { 0 };
    if let Some((ins, outs, _stage)) = walk_multisync(ext, read, false)? {
        plan.bin_in = ins;
        plan.out = outs;
        plan.multisync = true;
    } else {
        if in_sync != 0 { plan.bin_in.push(in_sync); }
        if out_sync != 0 { plan.out.push(out_sync); }
    }
    Ok(plan)
}

/// The CSD half of an indirect-CSD CPU job (`SUBMIT_CPU` + `DRM_V3D_EXT_ID_CPU_INDIRECT_CSD`):
/// the core hands over the user's own extension chain, which is `MULTI_SYNC -> CPU_INDIRECT_CSD`
/// (any order; Linux `v3d_get_extensions`). The CPU extensions (ids 2..=7) are skipped here, the
/// core already parsed them; only the MULTI_SYNC out-syncs matter, they receive the CSD fence
/// (Linux gives them to the cache-clean job that follows the CSD, which is part of our CSD job).
pub fn plan_syncs_csd_cpu(extensions: u64, read: &mut dyn FnMut(u64, &mut [u8]) -> bool)
    -> Result<SyncPlan, SubmitError> {
    let mut plan = SyncPlan::default();
    if let Some((ins, outs, _stage)) = walk_multisync(extensions, read, true)? {
        plan.bin_in = ins;
        plan.out = outs;
        plan.multisync = true;
    }
    Ok(plan)
}

/// Walks the extension chain; `Some((in_syncs, out_syncs, wait_stage))` when MULTI_SYNC is present.
fn walk_multisync(ext: u64, read: &mut dyn FnMut(u64, &mut [u8]) -> bool, cpu_tail: bool)
    -> Result<Option<(Vec<u32>, Vec<u32>, u32)>, SubmitError> {
    let mut found = None;
    let mut next = ext;
    let mut n = 0;
    while next != 0 {
        n += 1;
        if n > MAX_EXTENSIONS { return Err(SubmitError::Inval); }
        let mut hdr = [0u8; 16];
        if !read(next, &mut hdr) { return Err(SubmitError::Fault); }
        let id = u32_at(&hdr, 8);
        let flags = u32_at(&hdr, 12);
        if cpu_tail && flags == 0 && (EXT_ID_CPU_FIRST..=EXT_ID_CPU_LAST).contains(&id) {
            next = u64_at(&hdr, 0);
            continue;
        }
        if id != EXT_ID_MULTI_SYNC || flags != 0 || found.is_some() { return Err(SubmitError::Inval); }
        let mut ms = [0u8; MULTI_SYNC_SIZE];
        if !read(next, &mut ms) { return Err(SubmitError::Fault); }
        let (in_ptr, out_ptr) = (u64_at(&ms, 16), u64_at(&ms, 24));
        let (in_n, out_n, stage, pad) = (u32_at(&ms, 32), u32_at(&ms, 36), u32_at(&ms, 40), u32_at(&ms, 44));
        if pad != 0 || in_n > MAX_SYNCS || out_n > MAX_SYNCS || stage > QUEUE_CPU { return Err(SubmitError::Inval); }
        let ins = read_sems(in_ptr, in_n, read)?;
        let outs = read_sems(out_ptr, out_n, read)?;
        found = Some((ins, outs, stage));
        next = u64_at(&hdr, 0);
    }
    Ok(found)
}

/// `struct drm_v3d_submit_tfu` (88 bytes).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TfuArgs {
    pub regs: super::queue::TfuRegs,
    /// First = output BO; the list ends at the first 0.
    pub bo_handles: [u32; 4],
    pub in_sync: u32,
    pub out_sync: u32,
    pub flags: u32,
    pub extensions: u64,
}

impl TfuArgs {
    pub fn parse(b: &[u8; SUBMIT_TFU_SIZE]) -> Self {
        let mut coef = [0u32; 4];
        let mut bo_handles = [0u32; 4];
        for i in 0..4 {
            coef[i] = u32_at(b, 28 + 4 * i);
            bo_handles[i] = u32_at(b, 44 + 4 * i);
        }
        TfuArgs {
            regs: super::queue::TfuRegs {
                icfg: u32_at(b, 0), iia: u32_at(b, 4), iis: u32_at(b, 8), ica: u32_at(b, 12),
                iua: u32_at(b, 16), ioa: u32_at(b, 20), ios: u32_at(b, 24), coef, ioc: u32_at(b, 80),
            },
            bo_handles, in_sync: u32_at(b, 60), out_sync: u32_at(b, 64), flags: u32_at(b, 68),
            extensions: u64_at(b, 72),
        }
    }

    pub fn validate(&self) -> Result<(), SubmitError> {
        if self.flags & !SUBMIT_EXTENSION != 0 { return Err(SubmitError::Inval); }
        if (self.flags & SUBMIT_EXTENSION != 0) != (self.extensions != 0) { return Err(SubmitError::Inval); }
        Ok(())
    }

    /// The TFU takes raw GPU virtual addresses in IIA and IOA. Each client's jobs run in its own
    /// MMU context (the job's `ctx`, switched in before the TFU is armed, like CL/CSD), so a stray
    /// access cannot reach another client; this check keeps a job inside the BOs it lists and
    /// turns a would-be MMU fault into an early EINVAL (defence in depth).
    ///
    /// `dst` is the span (va, size) of `bo_handles[0]`, `src` that of `bo_handles[1]` (`None`
    /// when the list has one entry, source == destination). The written extent is derived from the
    /// register fields (see `tfu_dst_extent`: output type -> texel size, IOC tiling + stride,
    /// UIF/UB padding, mip chain below IOA) and must lie inside `dst`; the source extent
    /// (`tfu_src_extent`: IFORMAT tiling, IIS stride) inside the BO that holds IIA. Unsupported
    /// formats (sand, YCbCr, unknown output types) are EINVAL: Mesa never emits them.
    pub fn check(&self, dst: Option<(u64, u64)>, src: Option<(u64, u64)>) -> Result<(), SubmitError> {
        let (dva, dsz) = dst.ok_or(SubmitError::Inval)?;
        let (lo, hi) = tfu_dst_extent(&self.regs).ok_or(SubmitError::Inval)?;
        // Only the low 6 bits of the addresses can be ignored by the hardware; start from the
        // aligned-down address, end from the raw one.
        let ioa = self.regs.ioa as u64;
        let start = (ioa & !0x3f).checked_sub(lo).ok_or(SubmitError::Inval)?;
        if start < dva || ioa + hi > dva + dsz { return Err(SubmitError::Inval); }
        let (sbytes, _) = tfu_src_extent(&self.regs).ok_or(SubmitError::Inval)?;
        let iia = self.regs.iia as u64;
        let fits = |(va, sz): (u64, u64)| (iia & !0x3f) >= va && iia + sbytes <= va + sz;
        if !fits((dva, dsz)) && !src.map_or(false, fits) { return Err(SubmitError::Inval); }
        Ok(())
    }

    /// The BO handles up to the first 0 (Linux `v3d_submit_tfu_ioctl`).
    pub fn handles(&self) -> Vec<u32> { self.bo_handles.iter().copied().take_while(|&h| h != 0).collect() }
}

// ── TFU extents (V3D 7.1 register fields; Mesa `v3dX(tfu)` / `v3dX(meta_emit_tfu_job)`) ──

const TFU_ICFG_OTYPE_SHIFT: u32 = 16; // [22:16] output texture type
const TFU_ICFG_IFORMAT_SHIFT: u32 = 23; // [27:23] input layout
const TFU_IOC_DIMTW: u32 = 1; // do not write level 0, only the levels below
const TFU_IOC_NUMMM_SHIFT: u32 = 4; // [7:4] mip levels after the first
const TFU_IOC_FORMAT_SHIFT: u32 = 12; // [14:12] output layout
const TFU_IOC_STRIDE_SHIFT: u32 = 16; // [31:16] UIF: blocks per column; raster: pixels per row
/// Hardware layout of an image (the only ones the TFU reads or writes).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TfuTiling { Raster, Linear, Ub1, Ub2, Uif }

/// Bytes per texel (per block for the compressed ETC2/EAC types, whose size is given in blocks)
/// of the TFU output types Mesa's `tfu_supports_tex_format` accepts. `None` = unsupported.
pub fn tfu_texel_bytes(otype: u32) -> Option<u64> {
    Some(match otype {
        // 96..=115: the V3D 7.1 integer formats (v3dv copies go through the UINT type of the
        // right size) and A1_RGB5.
        0 | 1 | 25 | 96 | 97 => 1,
        2 | 3 | 6 | 7 | 8 | 10 | 11 | 16 | 98 | 99 | 102 | 103 | 115 => 2,
        4 | 5 | 9 | 12 | 13 | 17 | 19 | 20 | 29 | 100 | 101 | 104 | 105 | 108 | 109 | 114 => 4,
        14 | 15 | 18 | 30 | 32..=35 | 106 | 107 | 110 | 111 => 8,
        31 | 36..=38 | 112 | 113 => 16,
        _ => return None,
    })
}

/// (utile width, utile height) in texels: a utile is 64 bytes.
fn utile(cpp: u64) -> (u64, u64) {
    match cpp { 1 => (8, 8), 2 => (8, 4), 4 => (4, 4), 8 => (4, 2), _ => (2, 2) }
}
fn align_up(v: u64, a: u64) -> u64 { (v + a - 1) / a * a }
fn minify(v: u64, l: u32) -> u64 { (v >> l).max(1) }

/// Bytes a w x h image occupies in `t` (the allocation Mesa makes: UIF width padded to a
/// 4-block column group, `stride` = UIF blocks per column / raster texels per row).
fn tfu_image_bytes(t: TfuTiling, w: u64, h: u64, cpp: u64, stride: u64) -> Option<u64> {
    let (uw, uh) = utile(cpp);
    Some(match t {
        TfuTiling::Raster => ((h - 1) * stride + w) * cpp,
        TfuTiling::Linear => align_up(w, uw) * align_up(h, uh) * cpp,
        TfuTiling::Ub1 => align_up(w, 2 * uw) * align_up(h, 2 * uh) * cpp,
        TfuTiling::Ub2 => align_up(w, 4 * uw) * align_up(h, 2 * uh) * cpp,
        TfuTiling::Uif => {
            if stride * 2 * uh < h { return None; } // column shorter than the image
            align_up(w, 8 * uw) * stride * 2 * uh * cpp
        }
    })
}

/// Bytes of levels `hi ..= lo` in Mesa's `v3d_setup_slices` layout of an image with level-0 size
/// `w0` x `h0` (levels laid out from the smallest up, 2D, one layer) = the distance from the base
/// of level `hi` to that of level `lo - 1`: with a TFU base level `b` the levels `b+1 ..= b+n` sit
/// below IOA (`lo = b + 1`, `hi = b + n`).
pub fn mesa_chain_range(w0: u64, h0: u64, cpp: u64, lo: u32, hi: u32) -> u64 {
    let (uw, uh) = utile(cpp);
    let (ubw, ubh) = (2 * uw, 2 * uh);
    let pw = 2 * (minify(w0, 1)).next_power_of_two();
    let ph = 2 * (minify(h0, 1)).next_power_of_two();
    let mut offset = 0u64;
    for i in (lo..=hi).rev() {
        let (lw, lh) = if i < 2 { (minify(w0, i), minify(h0, i)) } else { (minify(pw, i), minify(ph, i)) };
        let (lw, lh) = if lw <= uw || lh <= uh {
            (align_up(lw, uw), align_up(lh, uh))
        } else if lw <= ubw {
            (align_up(lw, ubw), align_up(lh, ubh))
        } else if lw <= 2 * ubw {
            (align_up(lw, 2 * ubw), align_up(lh, ubh))
        } else {
            let lw = align_up(lw, 4 * ubw);
            let lh = align_up(lh, ubh);
            // v3d_get_ub_pad: rows of UIF blocks, page-cache = 32 rows, page = 4 rows.
            let hub = lh / ubh;
            let off = hub % 32;
            let pad = if off == 0 { 0 }
                else if off < 6 { if hub < 32 { 0 } else { 6 - off } }
                else if off > 26 { 32 - off } else { 0 };
            (lw, lh + pad * ubh)
        };
        let mut total = lh * lw * cpp;
        if i == 1 && lw > 4 * ubw && lh > 26 * ubh { total = align_up(total, 4096); }
        offset += total;
    }
    offset
}

/// Highest base level considered when the base level is unknown (IOS only gives its size).
const TFU_MAX_BASE_LEVEL: u32 = 14;

/// Distance from IOA down to the start of the `n` levels written below it. IOS is the size of the
/// TFU's base level `b`, which the registers do not give (Mesa's `v3dX(tfu)` passes `b > 0` for
/// `glGenerateMipmap`); its layout depends on the level-0 size and on the level indices (levels
/// 0/1 use their own size, deeper ones the power-of-two rounded one). So evaluate the chain for
/// every base level `b` and every level-0 size that minifies to IOS and take the smallest: a
/// legit job fits the hypothesis that is true for it, so it is never rejected.
fn mesa_chain_below(w: u64, h: u64, cpp: u64, n: u32) -> u64 {
    let mut best = u64::MAX;
    for b in 0..=TFU_MAX_BASE_LEVEL {
        let span = (1u64 << b) - 1;
        for w0 in [w << b, (w << b) + span] {
            for h0 in [h << b, (h << b) + span] {
                best = best.min(mesa_chain_range(w0, h0, cpp, b + 1, b + n));
            }
        }
    }
    best
}

/// Input layout of ICFG IFORMAT (V3D 7.1): raster or the tiled layouts, no sand.
fn tfu_iformat(icfg: u32) -> Option<TfuTiling> {
    Some(match (icfg >> TFU_ICFG_IFORMAT_SHIFT) & 0x1f {
        0 => TfuTiling::Raster,
        // V3D 7.1 encoding as Mesa 26 programs it (LINEARTILE .. UIF_XOR = 3..7, like IOC FORMAT);
        // the 11..15 of Mesa 25's v3d_tfu.h were wrong and made the kernel refuse every tiled
        // source on the Pi ("Failed to submit TFU job").
        3 => TfuTiling::Linear,
        4 => TfuTiling::Ub1,
        5 => TfuTiling::Ub2,
        6 | 7 => TfuTiling::Uif,
        _ => return None,
    })
}

/// Source extent: (bytes read from IIA, texel size).
pub fn tfu_src_extent(r: &super::queue::TfuRegs) -> Option<(u64, u64)> {
    let (w, h) = ((r.ios & 0xffff) as u64, (r.ios >> 16) as u64);
    if w == 0 || h == 0 { return None; }
    let cpp = tfu_texel_bytes((r.icfg >> TFU_ICFG_OTYPE_SHIFT) & 0x7f)?;
    let t = tfu_iformat(r.icfg)?;
    // IIS: raster = row stride in texels, UIF = blocks per column.
    let stride = (r.iis & 0xffff) as u64;
    Some((tfu_image_bytes(t, w, h, cpp, stride)?, cpp))
}

/// Destination extent as (bytes written below IOA, bytes written from IOA up). Level 0 goes at
/// IOA unless DIMTW; the `NUMMM` levels after it sit below it (Mesa lays levels out smallest
/// first).
pub fn tfu_dst_extent(r: &super::queue::TfuRegs) -> Option<(u64, u64)> {
    let (w, h) = ((r.ios & 0xffff) as u64, (r.ios >> 16) as u64);
    if w == 0 || h == 0 { return None; }
    let cpp = tfu_texel_bytes((r.icfg >> TFU_ICFG_OTYPE_SHIFT) & 0x7f)?;
    let t = match (r.ioc >> TFU_IOC_FORMAT_SHIFT) & 7 {
        0 => TfuTiling::Raster,
        3 => TfuTiling::Linear,
        4 => TfuTiling::Ub1,
        5 => TfuTiling::Ub2,
        6 | 7 => TfuTiling::Uif,
        _ => return None,
    };
    let stride = (r.ioc >> TFU_IOC_STRIDE_SHIFT) as u64;
    let n = (r.ioc >> TFU_IOC_NUMMM_SHIFT) & 0xf;
    let dimtw = r.ioc & TFU_IOC_DIMTW != 0;
    let above = if dimtw { 0 } else { tfu_image_bytes(t, w, h, cpp, stride)? };
    // The hardware only knows IOS, so it lays the chain out as that of a level-0 image of IOS size
    // (with or without writing level 0).
    let below = if n == 0 { 0 } else { mesa_chain_below(w, h, cpp, n) };
    Some((below, above))
}

/// `struct drm_v3d_submit_csd` (88 bytes; 4 bytes of padding after `coef[4]`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CsdArgs {
    pub cfg: [u32; 7],
    pub coef: [u32; 4],
    pub bo_handles: u64,
    pub bo_handle_count: u32,
    pub in_sync: u32,
    pub out_sync: u32,
    pub perfmon_id: u32,
    pub extensions: u64,
    pub flags: u32,
}

impl CsdArgs {
    pub fn parse(b: &[u8; SUBMIT_CSD_SIZE]) -> Self {
        let mut cfg = [0u32; 7];
        for i in 0..7 { cfg[i] = u32_at(b, 4 * i); }
        let mut coef = [0u32; 4];
        for i in 0..4 { coef[i] = u32_at(b, 28 + 4 * i); }
        CsdArgs {
            cfg, coef, bo_handles: u64_at(b, 48), bo_handle_count: u32_at(b, 56), in_sync: u32_at(b, 60),
            out_sync: u32_at(b, 64), perfmon_id: u32_at(b, 68), extensions: u64_at(b, 72), flags: u32_at(b, 80),
        }
    }

    pub fn validate(&self) -> Result<(), SubmitError> {
        if self.flags & !SUBMIT_EXTENSION != 0 { return Err(SubmitError::Inval); }
        if (self.flags & SUBMIT_EXTENSION != 0) != (self.extensions != 0) { return Err(SubmitError::Inval); }
        Ok(())
    }

    /// Address hygiene for a dispatch that has work: the shader page (`cfg[5]`, low bits are
    /// threading flags) and the uniforms (`cfg[6]`, 4-byte aligned, 0 = none) must lie inside a
    /// listed BO (`spans` = `(va, size)` of every handle). With per-client page tables this is an
    /// early EINVAL instead of a GPU fault, not the security boundary (`v3d.csdcheck=0` disables).
    pub fn check(&self, spans: &[(u64, u64)]) -> Result<(), SubmitError> {
        if !super::queue::csd_has_work(&self.cfg) { return Ok(()); }
        let inside = |a: u64| spans.iter().any(|&(va, sz)| a >= va && a - va < sz);
        let shader = (self.cfg[5] & !0xfff) as u64;
        if !inside(shader) { return Err(SubmitError::Inval); }
        let uni = self.cfg[6];
        if uni != 0 {
            if uni & 3 != 0 || !inside(uni as u64) { return Err(SubmitError::Inval); }
        }
        Ok(())
    }
}

/// TFU self-test: a 64x64 R32F raster source converted to a UIF (no XOR) destination. TFU cannot
/// write raster (Mesa `v3dX(tfu)` refuses a raster destination), so the check is layout-free:
/// source pixel i = `TFU_TAG | i`, and the destination must hold every i exactly once.
pub const TFU_W: u32 = 64;
pub const TFU_H: u32 = 64;
pub const TFU_TAG: u32 = 0x7C00_0000;
pub const TFU_SRC_OFF: usize = 0;
pub const TFU_DST_OFF: usize = 0x4000;
pub const TFU_BO_SIZE: usize = 0x8000;
/// Mesa `TEXTURE_DATA_FORMAT_R32F` (cle/v3d_packet.xml).
pub const TEX_R32F: u32 = 29;

/// Phase F: should a successful probe arm the DRM v3d backend by itself?
/// Only once the MMU (and with it the CL queue) is up: without page tables every CREATE_BO
/// handed to Mesa would point at nothing. `v3d.arm=0` on the boot line keeps the device
/// disarmed (the old opt-in behaviour, for A/B against the firmware-FB softpipe path).
pub fn auto_arm_decision(mmu_up: bool, cmdline: &str) -> bool {
    mmu_up && !cmdline.split_ascii_whitespace().any(|t| t == "v3d.arm=0")
}

/// The TFU register block for the self-test (Mesa `v3dX(tfu)`, V3D 7.1 path).
pub fn tfu_selftest_regs(va: u32) -> super::queue::TfuRegs {
    // V3D71: ICFG IFORMAT [27:23] = RASTER (0), OTYPE [22:16] = texture type;
    // IOC FORMAT [14:12] = LINEARTILE(3) + (UIF_NO_XOR - LINEARTILE) = 6, STRIDE [31:16] =
    // padded_height / (2 * utile_h) = 64 / 8 for 4-byte pixels.
    super::queue::TfuRegs {
        icfg: TEX_R32F << 16,
        iia: va + TFU_SRC_OFF as u32,
        iis: TFU_W, // raster stride in pixels
        ica: 0,
        iua: 0,
        ioa: va + TFU_DST_OFF as u32,
        ioc: (6 << 12) | ((TFU_H / 8) << 16),
        ios: (TFU_H << 16) | TFU_W,
        coef: [0; 4],
    }
}

pub fn tfu_selftest_fill(bo: &mut [u8]) {
    for i in 0..(TFU_W * TFU_H) as usize {
        let o = TFU_SRC_OFF + 4 * i;
        bo[o..o + 4].copy_from_slice(&(TFU_TAG | i as u32).to_le_bytes());
    }
}

/// (distinct source pixels found, duplicates, foreign words) in the destination image.
pub fn tfu_selftest_check(dst: &[u8]) -> (u32, u32, u32) {
    let n = (TFU_W * TFU_H) as usize;
    let mut seen = [0u64; 64];
    let (mut found, mut dup, mut foreign) = (0u32, 0u32, 0u32);
    for w in dst[..4 * n].chunks_exact(4) {
        let v = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
        let i = (v & !TFU_TAG) as usize;
        if v & TFU_TAG != TFU_TAG || i >= n { foreign += 1; continue; }
        if seen[i / 64] & (1 << (i % 64)) != 0 { dup += 1; continue; }
        seen[i / 64] |= 1 << (i % 64);
        found += 1;
    }
    (found, dup, foreign)
}

fn read_sems(ptr: u64, count: u32, read: &mut dyn FnMut(u64, &mut [u8]) -> bool) -> Result<Vec<u32>, SubmitError> {
    let mut v = Vec::with_capacity(count as usize);
    for i in 0..count as u64 {
        let mut s = [0u8; SEM_SIZE];
        if !read(ptr + i * SEM_SIZE as u64, &mut s) { return Err(SubmitError::Fault); }
        let (handle, flags, point) = (u32_at(&s, 0), u32_at(&s, 4), u64_at(&s, 8));
        // No timeline syncobjs on this path; mbz must be zero.
        if handle == 0 || flags != 0 || point != 0 || u64_at(&s, 16) != 0 || u64_at(&s, 24) != 0 {
            return Err(SubmitError::Inval);
        }
        v.push(handle);
    }
    Ok(v)
}

/// CRC-32 (IEEE, reflected), for the self-test image.
pub fn crc32(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 { c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 }; }
    }
    !c
}

/// The image the self-test RCL must produce: every pixel = `CLEAR_COLOR` (little endian).
pub fn selftest_expected_crc() -> u32 {
    use super::selftest_cl::*;
    let mut c = !0u32;
    let px = CLEAR_COLOR.to_le_bytes();
    for _ in 0..(W * H) {
        for &b in px.iter() {
            c ^= b as u32;
            for _ in 0..8 { c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 }; }
        }
    }
    !c
}

/// Builds the self-test BO contents for a BO at GPU address `va` into `bo` (BO_SIZE bytes, zeroed).
/// Returns the (rcl_start, rcl_end) pair.
pub fn selftest_fill(bo: &mut [u8], va: u32) -> (u32, u32) {
    use super::selftest_cl::*;
    bo[RCL_OFF..RCL_OFF + RCL.len()].copy_from_slice(&RCL);
    bo[GTL_OFF..GTL_OFF + GTL.len()].copy_from_slice(&GTL);
    for &p in PATCHES.iter() {
        let w = u32_at(bo, p).wrapping_add(va);
        bo[p..p + 4].copy_from_slice(&w.to_le_bytes());
    }
    (va + RCL_OFF as u32, va + (RCL_OFF + RCL.len()) as u32)
}

#[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
pub use hw::*;

#[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
mod hw {
    use super::super::queue::{ClJob, ClQueue, JobKind, QueueEnv, Stats, Switch, EV_TFU_DONE, OVERFLOW_BYTES};
    use super::super::regs::V3dRegs;
    use crate::kenv::v3d::{mm, sched};
    use super::super::{irq, mmu, MmioRegs};
    use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
    use spin::Mutex;

    static QUEUE: Mutex<ClQueue> = Mutex::new(ClQueue::new());
    static PENDING: AtomicU32 = AtomicU32::new(0);
    /// A fence outside the queue signalled: look at the waiting jobs again.
    static RECHECK: AtomicBool = AtomicBool::new(false);
    static ACTIVE: AtomicBool = AtomicBool::new(false);
    static REGS: AtomicPtr<MmioRegs> = AtomicPtr::new(core::ptr::null_mut());
    static VER: AtomicU32 = AtomicU32::new(0);
    /// `v3d.csdcheck=0` turns the CSD address check off (a Mesa path that omits the shader or
    /// uniform BO from the list).
    static CSDCHECK: AtomicBool = AtomicBool::new(true);
    pub fn csd_check_enabled() -> bool { CSDCHECK.load(Ordering::Relaxed) }
    /// `v3d.sweep=0` turns the tick's INT_STS sweep off in IRQ mode (diagnostics: shows the raw lost-IRQ bug).
    static SWEEP: AtomicBool = AtomicBool::new(true);
    static CHUNKS: AtomicU32 = AtomicU32::new(0);
    /// Chunks mapped at bring-up; more are added (task context) while the pool runs low.
    const POOL_START: u32 = 4;
    const POOL_MAX: u32 = 32;
    const CHUNK_ORDER: usize = 6; // 256 KiB

    struct HwEnv;
    impl QueueEnv for HwEnv {
        fn now_ns(&self) -> u64 { sched::monotonic_ns() }
        fn fence_done(&self, f: u64) -> bool { crate::kenv::v3d::fence_signalled(f) }
        fn signal(&self, f: u64) { crate::kenv::v3d::syncobj_retire_fence(f) }
        fn reinit(&self, regs: &dyn V3dRegs) -> bool {
            let ok = mmu::reenable(regs);
            irq::enable(regs, VER.load(Ordering::Relaxed));
            // Done bits latched for the job the reset killed must not complete the next one.
            PENDING.store(0, Ordering::Release);
            ok
        }
        fn switch_pt(&self, regs: &dyn V3dRegs, pt_pa: u64) -> Switch {
            match mmu::switch_pt(regs, pt_pa) {
                mmu::SwitchResult::Done => Switch::Done,
                mmu::SwitchResult::Busy => Switch::Busy,
                mmu::SwitchResult::Failed => Switch::Failed,
            }
        }
    }

    fn regs() -> Option<&'static MmioRegs> {
        let p = REGS.load(Ordering::Acquire);
        if p.is_null() { None } else { Some(unsafe { &*p }) }
    }

    /// The real V3D CL queue is up (probe + MMU succeeded): ioctls take the hardware path.
    pub fn active() -> bool { ACTIVE.load(Ordering::Acquire) }

    pub fn stats() -> Stats { QUEUE.lock().stats }

    /// Events that came in while a caller held the lock without servicing the queue (`kick_missed`).
    static LEFT: AtomicU32 = AtomicU32::new(0);
    /// After a lock hold that did not service the queue: an interrupt in between found the lock taken and
    /// left its event in `PENDING`; without this it stays there until the next tick.
    fn kick_missed() {
        if PENDING.load(Ordering::Acquire) != 0 || RECHECK.load(Ordering::SeqCst) {
            LEFT.fetch_add(1, Ordering::Relaxed);
            service();
        }
    }

    /// Task context: the driver's part of `/proc/leandros_v3d`.
    pub fn timing_text() -> alloc::string::String {
        use super::super::timing::{text, RING};
        let mut recent = alloc::vec::Vec::with_capacity(RING);
        let (sum, st, now) = {
            let q = QUEUE.lock();
            recent.extend(q.timing.recent().copied());
            (q.timing.sum, q.stats, sched::monotonic_ns())
        };
        kick_missed();
        let mut s = alloc::format!("submitted {} completed {} switches {} resets {} left_events {}\n",
            st.submitted, st.completed, st.switches, st.resets, LEFT.load(Ordering::Relaxed));
        text(&mut s, now, &sum, &recent);
        s
    }

    /// Advances the queue with whatever interrupt bits are pending. Callable from any context:
    /// it only try-locks, and whoever holds the lock re-checks `PENDING` before leaving.
    pub fn service() {
        let r = match regs() { Some(r) => r, None => return };
        loop {
            let mut q = match QUEUE.try_lock() { Some(q) => q, None => return };
            let bits = PENDING.swap(0, Ordering::AcqRel);
            RECHECK.store(false, Ordering::SeqCst);
            q.service(r, &HwEnv, bits);
            drop(q);
            if PENDING.load(Ordering::Acquire) == 0 && !RECHECK.load(Ordering::SeqCst) { return; }
        }
    }

    /// An outside fence signalled (a flip's, from its vblank interrupt): a job waiting for it starts
    /// now instead of at the next tick.
    pub fn fence_kick() {
        if !active() { return; }
        RECHECK.store(true, Ordering::SeqCst);
        service();
    }

    fn core_hook(bits: u32) {
        // Bit 31 of the pending word is the hub's TFUC (`EV_TFU_DONE`), never a core bit.
        PENDING.fetch_or(bits & !EV_TFU_DONE, Ordering::AcqRel);
        service();
    }

    /// Hub interrupt (already acked by `irq`): TFUC completes the running TFU job.
    fn hub_hook(bits: u32) {
        if bits & super::super::regs::HUB_INT_TFUC != 0 {
            PENDING.fetch_or(EV_TFU_DONE, Ordering::AcqRel);
            service();
        }
    }

    /// Timer tick: the polled interrupt fallback, the hang timer and dependency re-checks.
    pub fn tick() {
        if !active() { return; }
        // Always sweep INT_STS: harmless in IRQ mode, and it rescues a done event whose interrupt was
        // not delivered (the Pi 5 binner then hung every GL job, resetting the GPU once a second).
        if SWEEP.load(Ordering::Relaxed) || irq::polled() { irq::poll(); }
        if irq::ACK_PENDING.swap(false, Ordering::AcqRel) {
            if let Some(r) = regs() { if !mmu::ack_faults(r) { irq::ACK_PENDING.store(true, Ordering::Release); } }
        }
        stats_line();
        let r = match regs() { Some(r) => r, None => return };
        let mut hang = None;
        let mut dep_timeout = None;
        if let Some(mut q) = QUEUE.try_lock() {
            if !q.idle() {
                let (phase, before, deps) = (q.running_phase(), q.stats.timeouts, q.stats.dep_timeouts);
                q.tick(r, &HwEnv);
                if q.stats.timeouts != before { hang = Some((phase, q.stats, q.hang_regs)); }
                if q.stats.dep_timeouts != deps { dep_timeout = Some(q.stats); }
            }
        }
        if let Some(st) = dep_timeout {
            if st.dep_timeouts <= 8 || st.dep_timeouts % 32 == 0 {
                crate::kenv::v3d::serial_debug(&alloc::format!(
                    "[v3d] job failed: its in-fence did not signal in {} s (dep_timeouts={} dropped={} submitted={} completed={})\n",
                    super::super::queue::DEP_TIMEOUT_NS / 1_000_000_000, st.dep_timeouts, st.dropped, st.submitted, st.completed));
            }
        }
        // A hang resets the GPU and bumps GLOBAL_RESET_COUNTER, which Mesa reads as an innocent
        // context reset (Firefox WebRender then drops its device): say so.
        if let Some((phase, st, hr)) = hang {
            if st.timeouts <= 8 || st.timeouts % 32 == 0 {
                crate::kenv::v3d::serial_debug(&alloc::format!(
                    "[v3d] HANG phase={:?} timeouts={} resets={} reset_fail={} submitted={} completed={} bin_done={} render_done={} outomem={} overflow_fail={} stray_irq={} pool_chunks={}\n",
                    phase, st.timeouts, st.resets, st.reset_fail, st.submitted, st.completed,
                    st.bin_done, st.render_done, st.outomem, st.overflow_fail, st.stray_irq,
                    CHUNKS.load(Ordering::Relaxed)));
                crate::kenv::v3d::serial_debug(&alloc::format!("[v3d] HANG regs ct0cs={:#x} ct0ca={:#x} ct0ra={:#x} ct1ca={:#x} ct1ra={:#x} int_sts={:#x} hub_msk_sts={:#x} mmu_ctl={:#x} vio_id={:#x} vio_addr={:#x} core_msk_sts={:#x} hub_int_sts={:#x} gic_core={} gic_hub={} core_dlv={} hub_dlv={} sweep={}\n", hr[0], hr[1], hr[2], hr[3], hr[4], hr[5], hr[6], hr[7], hr[8], hr[9], hr[10], hr[11],
                    crate::kenv::v3d::irq_line_state(irq::CORE_INTID), crate::kenv::v3d::irq_line_state(irq::HUB_INTID),
                    irq::CORE_DELIVERED.load(Ordering::Relaxed), irq::HUB_DELIVERED.load(Ordering::Relaxed), SWEEP.load(Ordering::Relaxed)));
            }
        }
        service();
    }

    fn add_chunk() -> bool {
        if CHUNKS.load(Ordering::Relaxed) >= POOL_MAX { return false; }
        let pa = match mm::buddy::alloc(CHUNK_ORDER) { Some(p) => p, None => return false };
        let va = match crate::kenv::v3d::va_alloc(OVERFLOW_BYTES as u64) {
            Some(v) => v,
            None => { mm::buddy::free(pa, CHUNK_ORDER); return false; }
        };
        if mmu::map_bo(va, pa as u64, OVERFLOW_BYTES as u64).is_err() {
            crate::kenv::v3d::va_free(va);
            mm::buddy::free(pa, CHUNK_ORDER);
            return false;
        }
        // Chunks are permanent: they move between the pool and jobs, never back to the allocator.
        if QUEUE.lock().add_chunk(va as u32) { CHUNKS.fetch_add(1, Ordering::Relaxed); }
        service();
        true
    }

    /// Task context: queues a job; `alloc_fence` runs under the queue lock so fence order equals
    /// submission order.
    /// A full queue (or a client that holds its share of it) hands the job back (its BO references are still the caller's).
    pub fn submit(mut job: ClJob, alloc_fence: &mut dyn FnMut() -> u64) -> Result<u64, ClJob> {
        if QUEUE.lock().free_chunks() < 2 { let _ = add_chunk(); }
        let fence = {
            let mut q = QUEUE.lock();
            if !q.has_room_for(&job) { return Err(job); }
            job.fence = alloc_fence();
            let f = job.fence;
            let _ = q.push(job); // cannot fail: space checked under the same lock
            f
        };
        service();
        Ok(fence)
    }

    /// Task context: drops completed jobs, handing each BO reference to `release`.
    pub fn reap(release: &mut dyn FnMut(u32)) {
        loop {
            let job = match QUEUE.lock().take_retired() { Some(j) => j, None => break };
            for &o in job.bos.iter() { release(o); }
            mmu::ctx_release(job.ctx);
        }
        kick_missed();
        if mmu::sweep_due() { sweep_ctxs(); }
    }

    /// Frees zombie client contexts (closed opens whose jobs are all reaped). Lock order
    /// QUEUE -> MMU; switches to the kernel table first if the zombie's table is the live one.
    pub fn sweep_ctxs() {
        let mut q = QUEUE.lock();
        let mut cur = q.cur_pt();
        mmu::sweep(&mut cur);
        q.set_cur_pt(cur);
    }

    /// `v3d.ctxstat=1` enables the periodic `[v3d] ctx` line (counters are in GET_PARAM 17..21).
    static CTXSTAT: AtomicBool = AtomicBool::new(false);
    static LAST_STAT_NS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    static LAST_STAT_SW: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    /// One `[v3d] ctx` line per minute while switching happens (only with `v3d.ctxstat=1`).
    fn stats_line() {
        if !CTXSTAT.load(Ordering::Relaxed) { return; }
        let now = sched::monotonic_ns();
        let last = LAST_STAT_NS.load(Ordering::Relaxed);
        if now.wrapping_sub(last) < 60_000_000_000 { return; }
        if LAST_STAT_NS.compare_exchange(last, now, Ordering::AcqRel, Ordering::Relaxed).is_err() { return; }
        let st = match QUEUE.try_lock() { Some(q) => q.stats, None => return };
        if st.switches == LAST_STAT_SW.swap(st.switches, Ordering::Relaxed) { return; }
        let (live, created, destroyed) = match mmu::ctx_stats() { Some(s) => s, None => return };
        crate::kenv::v3d::serial_debug(&alloc::format!(
            "[v3d] ctx live={} created={} destroyed={} switches={} switch_fail={} faults={}\n",
            live, created, destroyed, st.switches, st.switch_fail, irq::MMU_FAULTS.load(Ordering::Relaxed)));
    }

    /// GET_PARAM answers from the probed hardware; `None` for params the caller keeps answering.
    pub fn param(p: u32) -> Option<u64> {
        let rep = super::super::REPORT.lock();
        let rep = rep.as_ref()?;
        Some(match p {
            0 => regs().map(|r| r.hub_r(super::super::regs::HUB_UIFCFG)).unwrap_or(0) as u64,
            1 => rep.hub_ident1 as u64,
            2 => rep.hub_ident2 as u64,
            3 => rep.hub_ident3 as u64,
            4 => rep.core_ident0 as u64,
            5 => rep.core_ident1 as u64,
            6 => rep.core_ident2 as u64,
            7 => 1,  // SUPPORTS_TFU (phase D)
            8 => 1,  // SUPPORTS_CSD (phase D)
            9 => 1,  // CACHE_FLUSH
            10 => 0, // PERFMON
            11 => 1, // MULTISYNC_EXT
            12 => 1, // CPU_QUEUE (SUBMIT_CPU is handled in core: drivers/src/v3d_cpu.rs)
            13 => 0, // MAX_PERF_COUNTERS
            14 => 0, // SUPER_PAGES
            15 => QUEUE.lock().stats.resets,
            16 => 0,
            // Per-client MMU diagnostics (v3dmmutest): fault count, last faulting VA, switches,
            // refused switches, live contexts, jobs failed on a dependency that never signalled, jobs
            // started before an older one that still waited for a dependency, jobs taken in, render jobs done.
            17 => irq::MMU_FAULTS.load(Ordering::Relaxed),
            18 => irq::LAST_FAULT_VA.load(Ordering::Relaxed),
            19 => QUEUE.lock().stats.switches,
            20 => QUEUE.lock().stats.switch_fail,
            22 => QUEUE.lock().stats.dep_timeouts,
            23 => QUEUE.lock().stats.overtakes,
            24 => QUEUE.lock().stats.submitted,
            25 => QUEUE.lock().stats.render_done,
            21 => mmu::ctx_stats().map_or(0, |s| s.0 as u64),
            _ => return None,
        })
    }

    /// After the MMU came up (phase B): bring the queue up, then the boot self-test.
    /// kexec `dma_shutdown` hook: stop both control-list executors, wait
    /// (bounded) for the CLE and CSD to go idle, then switch the V3D MMU
    /// off so the next kernel does not inherit a page-table base inside
    /// memory it calls free. When a queue does not go idle the MMU stays on
    /// (a stray job then faults instead of writing physical memory) and
    /// the hook reports failure. A busy core first gets an SMS reset. TFU has no idle poll here: it is one-shot
    /// and already stopped because new jobs are refused (`ACTIVE`).
    fn kexec_shutdown() -> bool {
        const CTRUN: u32 = 1 << 5;
        const CTRSTP: u32 = 1 << 15;
        const CSD_ACTIVE: u32 = 0xff << 8;
        let p = REGS.load(Ordering::Acquire);
        if p.is_null() { return true; }
        ACTIVE.store(false, Ordering::Release);
        let r = unsafe { &*p };
        r.core_w(super::super::regs::CLE_CT0CS, CTRSTP);
        r.core_w(super::super::regs::CLE_CT1CS, CTRSTP);
        use super::super::regs::{CLE_CT0CS, CLE_CT1CS, CSD_STATUS};
        let poll_idle = || {
            for _ in 0..200_000 {
                let ct = r.core_r(CLE_CT0CS) | r.core_r(CLE_CT1CS);
                let csd = r.core_r(CSD_STATUS);
                if ct & CTRUN == 0 && csd & CSD_ACTIVE == 0 { return true; }
                core::hint::spin_loop();
            }
            false
        };
        let mut idle = poll_idle();
        if !idle {
            // Not idle: GMP stop, then an SMS reset with counted spins only (the timer
            // is off and IRQs are masked), and poll idle again.
            r.hub_w(super::super::regs::GMP_CFG, super::super::regs::GMP_CFG_STOP_REQ);
            for _ in 0..200_000 {
                if r.hub_r(super::super::regs::GMP_STATUS) & super::super::regs::GMP_STATUS_BUSY == 0 { break; }
                core::hint::spin_loop();
            }
            r.sms_w(super::super::regs::SMS_REE_CS, super::super::regs::SMS_STATE_RESET_REQ);
            for _ in 0..200_000 {
                let st = super::super::regs::sms_state(r.sms_r(super::super::regs::SMS_REE_CS));
                if st != super::super::regs::SMS_STATE_ISOLATING_FOR_RESET && st != super::super::regs::SMS_STATE_RESETTING { break; }
                core::hint::spin_loop();
            }
            idle = poll_idle();
        }
        if idle {
            // Let the GMP's AXI traffic drain before the next kernel's SMS reset.
            r.hub_w(super::super::regs::GMP_CFG, super::super::regs::GMP_CFG_STOP_REQ);
            for _ in 0..200_000 {
                if r.hub_r(super::super::regs::GMP_STATUS) & super::super::regs::GMP_STATUS_BUSY == 0 { break; }
                core::hint::spin_loop();
            }
            r.hub_w(mmu::MMU_CTL, 0);
        }
        idle
    }

    pub fn after_mmu(r: &'static MmioRegs, ver: u32, cmdline: &str) {
        REGS.store(r as *const MmioRegs as *mut MmioRegs, Ordering::Release);
        VER.store(ver, Ordering::Relaxed);
        QUEUE.lock().reserve();
        if cmdline.split_ascii_whitespace().any(|t| t == "v3d.sweep=0") { SWEEP.store(false, Ordering::Relaxed); }
        if cmdline.split_ascii_whitespace().any(|t| t == "v3d.ctxstat=1") { CTXSTAT.store(true, Ordering::Relaxed); }
        if cmdline.split_ascii_whitespace().any(|t| t == "v3d.csdcheck=0") { CSDCHECK.store(false, Ordering::Relaxed); }
        irq::set_core_hook(core_hook);
        irq::set_hub_hook(hub_hook);
        ACTIVE.store(true, Ordering::Release);
        crate::kenv::v3d::dma_quiesce_register("v3d", kexec_shutdown);
        for _ in 0..POOL_START { if !add_chunk() { break; } }
        crate::kenv::v3d::serial_debug(&alloc::format!(
            "[v3d] cl queue up pool={}x256K mode={}\n",
            CHUNKS.load(Ordering::Relaxed), if irq::polled() { "poll" } else { "irq" }));
        if cmdline.split_ascii_whitespace().any(|t| t == "v3d.selftest=0") {
            crate::kenv::v3d::serial_debug("[v3d] selftest skipped (v3d.selftest=0)\n");
            return;
        }
        selftest(r);
        selftest_tfu(r);
    }

    /// Phase D: a 64x64 raster -> UIF TFU conversion, checked as a permutation of the source.
    fn selftest_tfu(r: &'static MmioRegs) {
        use super::{tfu_selftest_check, tfu_selftest_fill, tfu_selftest_regs, TFU_BO_SIZE, TFU_DST_OFF, TFU_H, TFU_W};
        let t0 = sched::monotonic_ns();
        let order = 3; // 32 KiB
        let fail = |why: &str| crate::kenv::v3d::serial_debug(&alloc::format!("[v3d] selftest tfu fail {}\n", why));
        let pa = match mm::buddy::alloc(order) { Some(p) => p, None => return fail("nomem") };
        let k = mm::phys_to_virt(pa) as *mut u8;
        let va = match crate::kenv::v3d::va_alloc(TFU_BO_SIZE as u64) {
            Some(v) => v,
            None => { mm::buddy::free(pa, order); return fail("nova"); }
        };
        let bo = unsafe { core::slice::from_raw_parts_mut(k, TFU_BO_SIZE) };
        bo.fill(0);
        tfu_selftest_fill(bo);
        if mmu::map_bo(va, pa as u64, TFU_BO_SIZE as u64).is_err() {
            crate::kenv::v3d::va_free(va);
            mm::buddy::free(pa, order);
            return fail("map");
        }
        let before = QUEUE.lock().stats;
        let job = ClJob { kind: JobKind::Tfu(tfu_selftest_regs(va as u32)), ..Default::default() };
        let fence = match submit(job, &mut || crate::kenv::v3d::alloc_fence_id()) {
            Ok(f) => f,
            Err(_) => return fail("queue-full"),
        };
        let deadline = t0 + 200_000_000;
        let mut done = false;
        while sched::monotonic_ns() < deadline {
            irq::poll();
            service();
            if crate::kenv::v3d::fence_signalled(fence) { done = true; break; }
            core::hint::spin_loop();
        }
        if !done { QUEUE.lock().reset(r, &HwEnv); }
        let after = QUEUE.lock().stats;
        reap(&mut |_| {});
        let tfuc = after.tfu_done - before.tfu_done;
        let t = (sched::monotonic_ns() - t0) / 1000;
        if !done || after.resets != before.resets {
            return crate::kenv::v3d::serial_debug(&alloc::format!(
                "[v3d] selftest tfu fail timeout tfuc={} tfu_cs=0x{:08x} hub_int=0x{:08x} t={}us\n",
                tfuc, r.hub_r(super::super::regs::TFU_CS), r.hub_r(super::super::regs::HUB_INT_STS), t));
        }
        let n = (TFU_W * TFU_H * 4) as usize;
        mmu::dcache_clean_inval(k as usize + TFU_DST_OFF, n);
        let img = &bo[TFU_DST_OFF..TFU_DST_OFF + n];
        let crc = super::crc32(img);
        let (found, dup, foreign) = tfu_selftest_check(img);
        let px0 = u32::from_le_bytes([img[0], img[1], img[2], img[3]]);
        mmu::unmap_bo(va, TFU_BO_SIZE as u64);
        crate::kenv::v3d::va_free(va);
        mm::buddy::free(pa, order);
        if found == TFU_W * TFU_H {
            crate::kenv::v3d::serial_debug(&alloc::format!(
                "[v3d] selftest tfu copy ok perm={}/4096 crc=0x{:08x} tfuc={} t={}us\n", found, crc, tfuc, t));
        } else {
            crate::kenv::v3d::serial_debug(&alloc::format!(
                "[v3d] selftest tfu fail mismatch perm={}/4096 dup={} foreign={} px0=0x{:08x} crc=0x{:08x} tfuc={} t={}us\n",
                found, dup, foreign, px0, crc, tfuc, t));
        }
    }

    fn selftest(r: &'static MmioRegs) {
        use super::super::selftest_cl::*;
        let t0 = sched::monotonic_ns();
        let order = 3; // 32 KiB >= BO_SIZE
        let fail = |why: &str| crate::kenv::v3d::serial_debug(&alloc::format!("[v3d] selftest clear fail {}\n", why));
        let pa = match mm::buddy::alloc(order) { Some(p) => p, None => return fail("nomem") };
        let k = mm::phys_to_virt(pa) as *mut u8;
        let va = match crate::kenv::v3d::va_alloc(BO_SIZE as u64) {
            Some(v) => v,
            None => { mm::buddy::free(pa, order); return fail("nova"); }
        };
        let bo = unsafe { core::slice::from_raw_parts_mut(k, BO_SIZE) };
        bo.fill(0);
        let (rs, re) = super::selftest_fill(bo, va as u32);
        // map_bo cleans + invalidates the cacheable alias, so the GPU sees the CL bytes.
        if mmu::map_bo(va, pa as u64, BO_SIZE as u64).is_err() {
            crate::kenv::v3d::va_free(va);
            mm::buddy::free(pa, order);
            return fail("map");
        }
        let before = QUEUE.lock().stats;
        let job = ClJob { rcl_start: rs, rcl_end: re, ..Default::default() };
        let fence = match submit(job, &mut || crate::kenv::v3d::alloc_fence_id()) {
            Ok(f) => f,
            Err(_) => return fail("queue-full"),
        };
        let deadline = t0 + 200_000_000;
        let mut done = false;
        while sched::monotonic_ns() < deadline {
            irq::poll(); // harmless in IRQ mode; the only driver when IRQs are off this early
            service();
            if crate::kenv::v3d::fence_signalled(fence) { done = true; break; }
            core::hint::spin_loop();
        }
        if !done {
            // Kill it now rather than wait for the 500 ms hang timer.
            QUEUE.lock().reset(r, &HwEnv);
        }
        let after = QUEUE.lock().stats;
        reap(&mut |_| {});
        let frdone = after.render_done - before.render_done;
        let t = (sched::monotonic_ns() - t0) / 1000;
        if !done || after.resets != before.resets {
            // The GPU may still hold the BO: leak it.
            return crate::kenv::v3d::serial_debug(&alloc::format!(
                "[v3d] selftest clear fail timeout frdone={} ct1ca=0x{:08x} ct1cs=0x{:08x} int=0x{:08x} t={}us\n",
                frdone, r.core_r(super::super::regs::CLE_CT1CA), r.core_r(super::super::regs::CLE_CT1CS),
                r.core_r(super::super::regs::CTL_INT_STS), t));
        }
        mmu::dcache_clean_inval(k as usize + IMG_OFF, (STRIDE * H) as usize);
        let img = &bo[IMG_OFF..IMG_OFF + (STRIDE * H) as usize];
        let crc = super::crc32(img);
        let want = super::selftest_expected_crc();
        let bad = img.chunks_exact(4).filter(|p| u32::from_le_bytes([p[0], p[1], p[2], p[3]]) != CLEAR_COLOR).count();
        let first = u32::from_le_bytes([img[0], img[1], img[2], img[3]]);
        mmu::unmap_bo(va, BO_SIZE as u64);
        crate::kenv::v3d::va_free(va);
        mm::buddy::free(pa, order);
        if crc == want {
            crate::kenv::v3d::serial_debug(&alloc::format!("[v3d] selftest clear crc=0x{:08x} ok frdone={} t={}us\n", crc, frdone, t));
        } else {
            crate::kenv::v3d::serial_debug(&alloc::format!(
                "[v3d] selftest clear fail mismatch crc=0x{:08x} want=0x{:08x} bad={}/4096 px0=0x{:08x} frdone={} t={}us\n",
                crc, want, bad, first, frdone, t));
        }
    }
}
