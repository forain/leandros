//! V3D `DRM_IOCTL_V3D_SUBMIT_CPU`: argument and extension parsing plus the pure part of every CPU
//! job type, with no kernel dependency. `drm_device_interface` owns the BO / syncobj access and
//! the waits; this file decides what is valid and what bytes get written.
//! Host-tested in drivers/v3d-tests, which includes this file verbatim.
//!
//! Mirrors Linux 6.8+ (checked against v6.12):
//!   * `include/uapi/drm/v3d_drm.h`: `struct drm_v3d_submit_cpu` (24 bytes) and the extension
//!     structs `drm_v3d_indirect_csd`, `drm_v3d_timestamp_query`, `drm_v3d_reset_timestamp_query`,
//!     `drm_v3d_copy_timestamp_query`, `drm_v3d_reset_performance_query`,
//!     `drm_v3d_copy_performance_query`, `drm_v3d_multi_sync`;
//!   * `drivers/gpu/drm/v3d/v3d_submit.c`: `v3d_submit_cpu_ioctl`, `v3d_get_extensions`,
//!     `v3d_get_multisync_submit_deps`, `v3d_get_cpu_indirect_csd_params`,
//!     `v3d_get_cpu_timestamp_query_params`, `v3d_get_cpu_reset_timestamp_params`,
//!     `v3d_get_cpu_copy_query_results_params`, `v3d_get_cpu_reset_performance_params`,
//!     `v3d_get_cpu_copy_performance_query_params`, `v3d_copy_query_info`, `cpu_job_bo_handle_count`;
//!   * `drivers/gpu/drm/v3d/v3d_sched.c`: `v3d_rewrite_csd_job_wg_counts_from_indirect`,
//!     `v3d_timestamp_query`, `v3d_reset_timestamp_queries`, `v3d_copy_query_results`,
//!     `v3d_reset_performance_queries`, `v3d_copy_performance_query`, `write_to_buffer`.
//!
//! Deliberate differences from Linux (all of them stricter, none changes a valid submission):
//! every offset / stride / uniform index a job would write through is bounds-checked against its BO
//! (Linux trusts userspace and writes through `bo->vaddr + offset`), the extension chain, the number
//! of sync entries and the number of queries are capped, and a perfmon is never found (this driver
//! has none: `DRM_V3D_PARAM_SUPPORTS_PERFMON` is 0), which is what Linux does for an unknown id.
use alloc::vec::Vec;

pub const SUBMIT_CPU_SIZE: usize = 24;
pub const SUBMIT_CSD_SIZE: usize = 88;
pub const SUBMIT_EXTENSION: u32 = 0x02;

pub const EXT_MULTI_SYNC: u32 = 0x01;
pub const EXT_INDIRECT_CSD: u32 = 0x02;
pub const EXT_TIMESTAMP_QUERY: u32 = 0x03;
pub const EXT_RESET_TIMESTAMP_QUERY: u32 = 0x04;
pub const EXT_COPY_TIMESTAMP_QUERY: u32 = 0x05;
pub const EXT_RESET_PERFORMANCE_QUERY: u32 = 0x06;
pub const EXT_COPY_PERFORMANCE_QUERY: u32 = 0x07;

/// `enum v3d_queue`: the `wait_stage` a MULTI_SYNC in-sync list applies to.
pub const QUEUE_CPU: u32 = 5;

pub const EXT_HDR_SIZE: usize = 16;
pub const MULTI_SYNC_SIZE: usize = 48;
pub const INDIRECT_CSD_SIZE: usize = 128;
pub const TIMESTAMP_QUERY_SIZE: usize = 40;
pub const RESET_TIMESTAMP_QUERY_SIZE: usize = 32;
pub const COPY_TIMESTAMP_QUERY_SIZE: usize = 48;
pub const RESET_PERFORMANCE_QUERY_SIZE: usize = 40;
pub const COPY_PERFORMANCE_QUERY_SIZE: usize = 56;
pub const SEM_SIZE: usize = 32;

/// Caps (Linux has none and relies on the allocator failing).
pub const MAX_EXTENSIONS: usize = 16;
pub const MAX_SYNCS: u32 = 256;
pub const MAX_QUERIES: u32 = 1 << 20;
pub const MAX_PERFMONS: u32 = 64;
/// `V3D_CSD_CFG012_WG_COUNT_SHIFT`.
pub const CSD_CFG012_WG_COUNT_SHIFT: u32 = 16;
/// "No uniform rewrite" marker in `wg_uniform_offsets`.
pub const NO_UNIFORM_REWRITE: u32 = 0xffff_ffff;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuError {
    /// EINVAL
    Inval,
    /// EFAULT (unreadable user memory)
    Fault,
    /// ENOENT
    NoEnt,
}

fn u32_at(b: &[u8], o: usize) -> u32 { u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }
fn u64_at(b: &[u8], o: usize) -> u64 { u32_at(b, o) as u64 | (u32_at(b, o + 4) as u64) << 32 }

/// `struct drm_v3d_submit_cpu`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SubmitCpuArgs {
    pub bo_handles: u64,
    pub bo_handle_count: u32,
    pub flags: u32,
    pub extensions: u64,
}

impl SubmitCpuArgs {
    pub fn parse(b: &[u8; SUBMIT_CPU_SIZE]) -> Self {
        SubmitCpuArgs { bo_handles: u64_at(b, 0), bo_handle_count: u32_at(b, 8), flags: u32_at(b, 12), extensions: u64_at(b, 16) }
    }
}

/// `struct drm_v3d_multi_sync`, reduced to what a CPU job needs. `ptr` is the user address of the
/// extension itself (the indirect-CSD half hands the chain on to the CSD queue).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MultiSync {
    pub ptr: u64,
    pub ins: Vec<u32>,
    pub outs: Vec<u32>,
    pub wait_stage: u32,
}

impl MultiSync {
    /// In-syncs gate the job only when `wait_stage` names the CPU queue (Linux `v3d_job_init`).
    pub fn gating_ins(&self) -> &[u32] { if self.wait_stage == QUEUE_CPU { &self.ins } else { &[] } }
}

/// One timestamp query: byte offset of its u64 in the timestamp BO, and its availability syncobj.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Query { pub offset: u32, pub sync: u32 }

/// `struct v3d_copy_query_results_info`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CopyInfo {
    pub do_64bit: bool,
    pub do_partial: bool,
    pub availability_bit: bool,
    pub offset: u32,
    pub stride: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndirectCsd {
    /// The embedded `struct drm_v3d_submit_csd` (88 bytes, little endian).
    pub submit: [u8; SUBMIT_CSD_SIZE],
    /// BO handle of the buffer the shader's uniforms live in (rewritten with the workgroup counts).
    pub indirect: u32,
    /// Offset in the job's BO 0 of the three u32 workgroup counts.
    pub offset: u32,
    pub wg_size: u32,
    pub wg_uniform_offsets: [u32; 3],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CpuJob {
    IndirectCsd(IndirectCsd),
    TimestampQuery(Vec<Query>),
    ResetTimestampQuery(Vec<Query>),
    CopyTimestampQuery { copy: CopyInfo, queries: Vec<Query> },
    /// The perfmon ids are read (EFAULT is reported) but never resolve: this driver has no perfmons.
    ResetPerformanceQuery { syncs: Vec<u32> },
    CopyPerformanceQuery { copy: CopyInfo, ncounters: u32, syncs: Vec<u32> },
}

impl CpuJob {
    /// `cpu_job_bo_handle_count[]`.
    pub fn bo_count(&self) -> u32 {
        match self {
            CpuJob::IndirectCsd(_) | CpuJob::TimestampQuery(_) | CpuJob::ResetTimestampQuery(_) => 1,
            CpuJob::CopyTimestampQuery { .. } => 2,
            CpuJob::ResetPerformanceQuery { .. } => 0,
            CpuJob::CopyPerformanceQuery { .. } => 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed {
    pub multisync: Option<MultiSync>,
    pub job: CpuJob,
}

type Read<'a> = &'a mut dyn FnMut(u64, &mut [u8]) -> bool;

/// `count` little-endian u32 from user memory (a fault is EFAULT). Chunked, so a hostile `count`
/// fails on its first unreadable chunk instead of allocating up front.
pub fn read_u32s(ptr: u64, count: u32, read: Read) -> Result<Vec<u32>, CpuError> {
    let mut v = Vec::with_capacity(count.min(1024) as usize);
    let mut done = 0u32;
    while done < count {
        let n = (count - done).min(1024) as usize;
        let mut buf = alloc::vec![0u8; n * 4];
        if !read(ptr.wrapping_add(done as u64 * 4), &mut buf) { return Err(CpuError::Fault); }
        for i in 0..n { v.push(u32_at(&buf, 4 * i)); }
        done += n as u32;
    }
    Ok(v)
}

/// `struct drm_v3d_sem` handles (Linux reads the whole struct and uses only `handle`).
fn read_sem_handles(ptr: u64, count: u32, read: Read) -> Result<Vec<u32>, CpuError> {
    let mut v = Vec::with_capacity(count.min(MAX_SYNCS) as usize);
    for i in 0..count as u64 {
        let mut s = [0u8; SEM_SIZE];
        if !read(ptr.wrapping_add(i * SEM_SIZE as u64), &mut s) { return Err(CpuError::Fault); }
        v.push(u32_at(&s, 0));
    }
    Ok(v)
}

fn read_ext<const N: usize>(ptr: u64, read: Read) -> Result<[u8; N], CpuError> {
    let mut b = [0u8; N];
    if !read(ptr, &mut b) { return Err(CpuError::Fault); }
    Ok(b)
}

fn read_queries(offsets: Option<u64>, syncs: u64, count: u32, base: u32, read: Read) -> Result<Vec<Query>, CpuError> {
    if count > MAX_QUERIES { return Err(CpuError::Inval); }
    let offs = match offsets { Some(p) => Some(read_u32s(p, count, read)?), None => None };
    let syncs = read_u32s(syncs, count, read)?;
    Ok((0..count as usize).map(|i| Query {
        offset: match &offs { Some(o) => o[i], None => base.wrapping_add(8u32.wrapping_mul(i as u32)) },
        sync: syncs[i],
    }).collect())
}

fn copy_info(b: &[u8]) -> CopyInfo {
    CopyInfo {
        do_64bit: b[16] != 0, do_partial: b[17] != 0, availability_bit: b[18] != 0,
        offset: u32_at(b, 20), stride: u32_at(b, 24),
    }
}

/// `v3d_copy_query_info`: per query a syncobj handle and a user pointer to `nperfmons` ids.
/// Returns the syncs; the ids are read for the fault check and dropped.
fn perf_query_info(syncs: u64, ids: u64, count: u32, nperfmons: u32, read: Read) -> Result<Vec<u32>, CpuError> {
    if count > MAX_QUERIES || nperfmons > MAX_PERFMONS || (count as u64) * (nperfmons as u64) > MAX_QUERIES as u64 {
        return Err(CpuError::Inval);
    }
    let syncs = read_u32s(syncs, count, read)?;
    for i in 0..count as u64 {
        let mut p = [0u8; 8];
        if !read(ids.wrapping_add(8 * i), &mut p) { return Err(CpuError::Fault); }
        read_u32s(u64_at(&p, 0), nperfmons, read)?;
    }
    Ok(syncs)
}

/// `v3d_submit_cpu_ioctl` up to the point it has the job: flags check, `v3d_get_extensions`, the
/// "must carry a CPU job extension" and BO-count checks, and the multisync in/out lists.
/// `read(user_addr, buf)` copies user memory (false = fault).
pub fn parse(a: &SubmitCpuArgs, read: Read) -> Result<Parsed, CpuError> {
    // `args->flags && !(args->flags & DRM_V3D_SUBMIT_EXTENSION)`
    if a.flags != 0 && a.flags & SUBMIT_EXTENSION == 0 { return Err(CpuError::Inval); }
    let mut job: Option<CpuJob> = None;
    let mut ms: Option<MultiSync> = None;
    if a.flags & SUBMIT_EXTENSION != 0 {
        let mut next = a.extensions;
        let mut n = 0;
        while next != 0 {
            n += 1;
            if n > MAX_EXTENSIONS { return Err(CpuError::Inval); }
            let hdr: [u8; EXT_HDR_SIZE] = read_ext(next, read)?;
            let id = u32_at(&hdr, 8);
            if id == EXT_MULTI_SYNC {
                // v3d_get_multisync_submit_deps
                if ms.as_ref().map_or(false, |m| !m.ins.is_empty() || !m.outs.is_empty()) { return Err(CpuError::Inval); }
                let b: [u8; MULTI_SYNC_SIZE] = read_ext(next, read)?;
                if u32_at(&b, 44) != 0 { return Err(CpuError::Inval); }
                let (in_n, out_n) = (u32_at(&b, 32), u32_at(&b, 36));
                if in_n > MAX_SYNCS || out_n > MAX_SYNCS { return Err(CpuError::Inval); }
                let outs = read_sem_handles(u64_at(&b, 24), out_n, read)?;
                // The in-syncs are read at job init (after the checks below); parse them here, the
                // order only decides which errno wins when several things are wrong.
                let ins = read_sem_handles(u64_at(&b, 16), in_n, read)?;
                ms = Some(MultiSync { ptr: next, ins, outs, wait_stage: u32_at(&b, 40) });
            } else {
                if !(EXT_INDIRECT_CSD..=EXT_COPY_PERFORMANCE_QUERY).contains(&id) { return Err(CpuError::Inval); }
                // "Two CPU job extensions were added to the same CPU job."
                if job.is_some() { return Err(CpuError::Inval); }
                job = Some(parse_cpu_ext(id, next, read)?);
            }
            next = u64_at(&hdr, 0);
        }
    }
    // "CPU job must have a CPU job user extension."
    let job = job.ok_or(CpuError::Inval)?;
    // "This CPU job was not submitted with the proper number of BOs."
    if a.bo_handle_count != job.bo_count() { return Err(CpuError::Inval); }
    Ok(Parsed { multisync: ms, job })
}

fn parse_cpu_ext(id: u32, ptr: u64, read: Read) -> Result<CpuJob, CpuError> {
    match id {
        EXT_INDIRECT_CSD => {
            let b: [u8; INDIRECT_CSD_SIZE] = read_ext(ptr, read)?;
            let mut submit = [0u8; SUBMIT_CSD_SIZE];
            submit.copy_from_slice(&b[EXT_HDR_SIZE..EXT_HDR_SIZE + SUBMIT_CSD_SIZE]);
            let o = EXT_HDR_SIZE + SUBMIT_CSD_SIZE; // 104
            Ok(CpuJob::IndirectCsd(IndirectCsd {
                submit, indirect: u32_at(&b, o), offset: u32_at(&b, o + 4), wg_size: u32_at(&b, o + 8),
                wg_uniform_offsets: [u32_at(&b, o + 12), u32_at(&b, o + 16), u32_at(&b, o + 20)],
            }))
        }
        EXT_TIMESTAMP_QUERY => {
            let b: [u8; TIMESTAMP_QUERY_SIZE] = read_ext(ptr, read)?;
            if u32_at(&b, 36) != 0 { return Err(CpuError::Inval); } // pad
            let count = u32_at(&b, 32);
            Ok(CpuJob::TimestampQuery(read_queries(Some(u64_at(&b, 16)), u64_at(&b, 24), count, 0, read)?))
        }
        EXT_RESET_TIMESTAMP_QUERY => {
            let b: [u8; RESET_TIMESTAMP_QUERY_SIZE] = read_ext(ptr, read)?;
            let (offset, count) = (u32_at(&b, 24), u32_at(&b, 28));
            Ok(CpuJob::ResetTimestampQuery(read_queries(None, u64_at(&b, 16), count, offset, read)?))
        }
        EXT_COPY_TIMESTAMP_QUERY => {
            let b: [u8; COPY_TIMESTAMP_QUERY_SIZE] = read_ext(ptr, read)?;
            if b[19] != 0 { return Err(CpuError::Inval); } // pad
            let count = u32_at(&b, 28);
            let queries = read_queries(Some(u64_at(&b, 32)), u64_at(&b, 40), count, 0, read)?;
            Ok(CpuJob::CopyTimestampQuery { copy: copy_info(&b), queries })
        }
        EXT_RESET_PERFORMANCE_QUERY => {
            let b: [u8; RESET_PERFORMANCE_QUERY_SIZE] = read_ext(ptr, read)?;
            let (count, nperfmons) = (u32_at(&b, 24), u32_at(&b, 28));
            Ok(CpuJob::ResetPerformanceQuery { syncs: perf_query_info(u64_at(&b, 16), u64_at(&b, 32), count, nperfmons, read)? })
        }
        EXT_COPY_PERFORMANCE_QUERY => {
            let b: [u8; COPY_PERFORMANCE_QUERY_SIZE] = read_ext(ptr, read)?;
            if b[19] != 0 { return Err(CpuError::Inval); } // pad
            let (nperfmons, ncounters, count) = (u32_at(&b, 28), u32_at(&b, 32), u32_at(&b, 36));
            let syncs = perf_query_info(u64_at(&b, 40), u64_at(&b, 48), count, nperfmons, read)?;
            Ok(CpuJob::CopyPerformanceQuery { copy: copy_info(&b), ncounters, syncs })
        }
        _ => Err(CpuError::Inval),
    }
}

// ---------------------------------------------------------------------------------------------
// Execution (the byte-level part of v3d_sched.c). Every function validates all its writes first
// and returns `Inval` without touching anything when one would leave its BO.

fn in_bo(size: usize, off: u64, len: u64) -> bool { off.checked_add(len).map_or(false, |e| e <= size as u64) }

/// `v3d_timestamp_query`: query 0 gets `now_ns`, every other query 0.
pub fn run_timestamp_query(bo: &mut [u8], queries: &[Query], now_ns: u64) -> Result<(), CpuError> {
    if queries.iter().any(|q| !in_bo(bo.len(), q.offset as u64, 8)) { return Err(CpuError::Inval); }
    for (i, q) in queries.iter().enumerate() {
        let o = q.offset as usize;
        bo[o..o + 8].copy_from_slice(&(if i == 0 { now_ns } else { 0 }).to_le_bytes());
    }
    Ok(())
}

/// `v3d_reset_timestamp_queries`: every query value back to 0 (the syncobjs are reset by the caller).
pub fn run_reset_timestamp_queries(bo: &mut [u8], queries: &[Query]) -> Result<(), CpuError> {
    if queries.iter().any(|q| !in_bo(bo.len(), q.offset as u64, 8)) { return Err(CpuError::Inval); }
    for q in queries { let o = q.offset as usize; bo[o..o + 8].fill(0); }
    Ok(())
}

/// `write_to_buffer`: word `idx` of a u32 or u64 array at byte `base`.
fn put_word(dst: &mut [u8], base: u64, idx: u64, do_64bit: bool, v: u64) {
    let sz = if do_64bit { 8 } else { 4 };
    let o = (base + idx * sz) as usize;
    if do_64bit { dst[o..o + 8].copy_from_slice(&v.to_le_bytes()); } else { dst[o..o + 4].copy_from_slice(&(v as u32).to_le_bytes()); }
}

/// Byte range check for a copy: `count` records `stride` apart from `copy.offset`, the last one
/// writing words `0..=last_word`.
pub fn copy_fits(dst_len: usize, copy: &CopyInfo, count: usize, last_word: u64) -> bool {
    if count == 0 { return true; }
    let sz = if copy.do_64bit { 8 } else { 4 };
    let last_start = copy.offset as u64 + (count as u64 - 1) * copy.stride as u64;
    in_bo(dst_len, last_start, (last_word + 1) * sz)
}

/// `v3d_copy_query_results`: per query `values[i]` (the u64 read from the timestamp BO) and `available[i]`. Word 0 = value when available or
/// partial, word 1 = availability when `availability_bit`.
pub fn run_copy_timestamp(dst: &mut [u8], copy: &CopyInfo, values: &[u64], available: &[bool]) -> Result<(), CpuError> {
    let n = values.len();
    if available.len() != n || !copy_fits(dst.len(), copy, n, if copy.availability_bit { 1 } else { 0 }) { return Err(CpuError::Inval); }
    let mut base = copy.offset as u64;
    for i in 0..n {
        if available[i] || copy.do_partial { put_word(dst, base, 0, copy.do_64bit, values[i]); }
        if copy.availability_bit { put_word(dst, base, 1, copy.do_64bit, available[i] as u64); }
        base += copy.stride as u64;
    }
    Ok(())
}

/// `v3d_copy_performance_query` with no perfmon ever found: `v3d_write_performance_query_result`
/// writes nothing, the availability word sits at index `ncounters`.
pub fn run_copy_performance(dst: &mut [u8], copy: &CopyInfo, ncounters: u32, available: &[bool]) -> Result<(), CpuError> {
    let n = available.len();
    // Without the availability bit nothing is written at all (no perfmon is ever found).
    if copy.availability_bit && !copy_fits(dst.len(), copy, n, ncounters as u64) { return Err(CpuError::Inval); }
    let mut base = copy.offset as u64;
    for i in 0..n {
        if copy.availability_bit { put_word(dst, base, ncounters as u64, copy.do_64bit, available[i] as u64); }
        base += copy.stride as u64;
    }
    Ok(())
}

/// `v3d_rewrite_csd_job_wg_counts_from_indirect`, the cfg half: from the three workgroup counts
/// rewrite `cfg[0..3]` and `cfg[4]` of the embedded submit_csd. Returns false (nothing changed)
/// when any count is 0, exactly as Linux returns early. u32 arithmetic wraps like the C code.
pub fn rewrite_csd_cfg(submit: &mut [u8; SUBMIT_CSD_SIZE], wg: [u32; 3], wg_size: u32) -> bool {
    if wg.iter().any(|&c| c == 0) { return false; }
    for i in 0..3 {
        submit[4 * i..4 * i + 4].copy_from_slice(&(wg[i] << CSD_CFG012_WG_COUNT_SHIFT).to_le_bytes());
    }
    let groups = wg_size.wrapping_add(15) / 16;
    let total = wg[0].wrapping_mul(wg[1]).wrapping_mul(wg[2]);
    submit[16..20].copy_from_slice(&groups.wrapping_mul(total).wrapping_sub(1).to_le_bytes());
    true
}

/// The uniform half: indices that must lie inside a uniform BO of `uni_len` bytes. `Inval` if a
/// non-skipped index is out of range (checked before anything is written).
pub fn check_uniform_rewrites(offsets: &[u32; 3], uni_len: usize) -> Result<(), CpuError> {
    for &i in offsets.iter() {
        if i != NO_UNIFORM_REWRITE && !in_bo(uni_len, i as u64 * 4, 4) { return Err(CpuError::Inval); }
    }
    Ok(())
}

pub fn apply_uniform_rewrites(uni: &mut [u8], offsets: &[u32; 3], wg: [u32; 3]) {
    for k in 0..3 {
        if offsets[k] != NO_UNIFORM_REWRITE {
            let o = offsets[k] as usize * 4;
            uni[o..o + 4].copy_from_slice(&wg[k].to_le_bytes());
        }
    }
}
