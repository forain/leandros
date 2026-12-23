//! V3D 7.1 job queue (openbugs #98 phases C + D): bin (CT0) + render (CT1) control-list jobs, TFU
//! jobs and CSD (compute) jobs share ONE pipeline: one job in flight across all of them, strictly
//! in submission order, so fences retire in order and the global fence watermark
//! (`syncobj_retire_fence`) stays exact. Phase D chose this over per-queue retirement: a
//! watermark cannot express "fence 7 (TFU) done, fence 6 (render) not yet", and every in-sync a
//! job can name is an older fence, so in-order execution never deadlocks; the cost is no TFU/CSD
//! overlap with bin/render (a throughput item, like bin/render overlap).
//!
//! Pure logic over the `V3dRegs` seam; the kernel glue (`submit.rs`, `aarch64 + rpi5`) owns the
//! lock, the fence ids and the BO references. Nothing here allocates while servicing an interrupt:
//! `push` reserves every vector the job can grow into, completed jobs move into a pre-reserved
//! `retired` ring and are dropped (BO refs released) later in task context by `take_retired`.
//!
//! Register sequences follow Linux `v3d_sched.c` / `v3d_gem.c` / `v3d_irq.c`:
//! - bin: invalidate caches; `PTB_BPOS = 0`; `CT0QMA/QMS` if qma; `CT0QTS = qts|EN` if qts;
//!   `CT0QBA`; `CT0QEA` starts it. Done = FLDONE.
//! - render: invalidate caches; `CT1QBA`; `CT1QEA` starts it. Done = FRDONE. Waits for bin.
//! - OUTOMEM: hand the binner a 256 KiB overflow chunk (`PTB_BPOA`, `PTB_BPOS`); the chunk stays
//!   attached to the job until render is done, then goes back to the pool.
//! - FLUSH_CACHE: the clean sequence (TMUWCF, then L2T clean) on the CPU before the fence signals.
//! - TFU (hub): IIA, IIS, ICA, IUA, IOA, IOC (7.1), IOS, COEF0-3 (7.1 always writes all four),
//!   then `ICFG = icfg | IOC` starts it. Done = hub TFUC (delivered here as `EV_TFU_DONE`).
//! - CSD (core): invalidate caches; `QUEUED_CFG1..6`; `CFG7 = 0` (7.1); `QUEUED_CFG0` starts it.
//!   Done = CSDDONE (bit 6 on 7.1). Every CSD job is followed by the cache clean (TMUWCF, L2T
//!   clean) before its fence signals: Linux's separate CACHE_CLEAN job, run on the CPU in order.
//!   A dispatch with zero workgroups in any dimension is not started (HW reads 0 as 65536).
//! - hang: every `HANG_TIMEOUT_NS` the running CT's CA/RA must have moved, else reset (GMP stop,
//!   SMS reset, re-init) and the job's fence signals with the job marked failed.
//! - dependency: a job at the head of the pipeline whose in-fences do not signal within
//!   `DEP_TIMEOUT_NS` fails (fence signalled, no reset: nothing of it runs on the GPU). One pipeline
//!   serves every client, so an endless wait would stop them all.
use super::ctx::CtxRef;
use super::regs::*;
use alloc::collections::VecDeque;
use alloc::vec::Vec;

pub const HANG_TIMEOUT_NS: u64 = 500_000_000;
/// How long the head job may wait for its dependencies while the GPU stands idle.
pub const DEP_TIMEOUT_NS: u64 = 10_000_000_000;
/// Hub TFUC, remapped into the core-bit word `service` takes (core INT bits stop at bit 6).
pub const EV_TFU_DONE: u32 = 1 << 31;
pub const OVERFLOW_BYTES: u32 = 256 * 1024;
/// Jobs queued + retired-but-not-reaped; the submit path waits for space beyond this.
pub const MAX_JOBS: usize = 64;
/// Overflow chunks one job may take before the hang timer has to resolve it.
pub const MAX_OVERFLOW_PER_JOB: usize = 16;
pub const MAX_CHUNKS: usize = 64;
/// Bounded register polls (cache clean, GMP drain, SMS reset).
pub const POLL_TIMEOUT_NS: u64 = 100_000_000;
pub const POLL_MAX_ITERS: u32 = 200_000;

/// `SLCACTL`: TVCCS | TDCCS | UCC | ICC, every slice.
pub const SLCACTL_INVALIDATE_ALL: u32 = 0x0F0F_0F0F;

/// Outcome of the job-start page-table switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Switch {
    Done,
    /// The MMU lock is held elsewhere: leave the job pending, a kick retries it.
    Busy,
    /// The flush timed out: the job must not start (never run on an unknown table).
    Failed,
}

/// The environment the queue runs in (kernel glue or a host test).
pub trait QueueEnv {
    fn now_ns(&self) -> u64;
    /// True once a dependency fence has signalled.
    fn fence_done(&self, fence: u64) -> bool;
    /// Signals the job's fence (in order).
    fn signal(&self, fence: u64);
    /// After a reset: MMU page table + enable, interrupt masks. False = could not re-init.
    fn reinit(&self, regs: &dyn V3dRegs) -> bool;
    /// Job-start switch of the MMU to table `pt_pa` (0 = the kernel table): barrier, base write,
    /// MMU cache flush + TLB clear, each bounded. Hosts without per-client tables keep the default.
    fn switch_pt(&self, _regs: &dyn V3dRegs, _pt_pa: u64) -> Switch { Switch::Done }
}

/// `drm_v3d_submit_tfu` register values (7.1).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TfuRegs {
    pub icfg: u32,
    pub iia: u32,
    pub iis: u32,
    pub ica: u32,
    pub iua: u32,
    pub ioa: u32,
    pub ioc: u32,
    pub ios: u32,
    pub coef: [u32; 4],
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    /// Bin + render control lists (the `bcl_*`/`rcl_*` fields).
    #[default]
    Cl,
    Tfu(TfuRegs),
    /// `cfg[0..7]` of `drm_v3d_submit_csd`.
    Csd([u32; 7]),
}

/// Whether a CSD config dispatches anything (Linux `v3d_csd_job_run`).
pub fn csd_has_work(cfg: &[u32; 7]) -> bool {
    cfg[0] >> 16 != 0 && cfg[1] >> 16 != 0 && cfg[2] >> 16 != 0
}

#[derive(Debug, Default)]
pub struct ClJob {
    pub kind: JobKind,
    pub fence: u64,
    pub bcl_start: u32,
    pub bcl_end: u32,
    pub rcl_start: u32,
    pub rcl_end: u32,
    pub qma: u32,
    pub qms: u32,
    pub qts: u32,
    /// Gate the bin job (or, with no bin, the render job). TFU/CSD jobs: gate the whole job.
    pub bin_deps: Vec<u64>,
    pub render_deps: Vec<u64>,
    pub flush_cache: bool,
    /// Opaque BO object references, released in task context after the fence.
    pub bos: Vec<u32>,
    /// Overflow chunk VAs handed to the binner for this job.
    pub overflow: Vec<u32>,
    /// False when the job was killed by a reset (or a cache clean timed out).
    pub ok: bool,
    /// The submitting client's page table (default = the kernel one).
    pub ctx: CtxRef,
}

impl ClJob {
    pub fn has_bin(&self) -> bool { self.bcl_start != self.bcl_end }
    pub fn has_render(&self) -> bool { self.rcl_start != self.rcl_end }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Bin,
    /// Bin done (or absent); render waits for its dependencies.
    WaitRender,
    Render,
    Tfu,
    Csd,
}

struct Running {
    job: ClJob,
    phase: Phase,
    deadline: u64,
    ca: u32,
    ra: u32,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Stats {
    pub submitted: u64,
    pub completed: u64,
    pub bin_done: u64,
    pub render_done: u64,
    pub outomem: u64,
    pub overflow_fail: u64,
    pub timeouts: u64,
    pub resets: u64,
    pub reset_fail: u64,
    pub clean_fail: u64,
    pub stray_irq: u64,
    pub tfu_done: u64,
    pub csd_done: u64,
    /// Page-table switches done / refused (flush timeout: the job was failed, not started).
    pub switches: u64,
    pub switch_fail: u64,
    /// Jobs failed because a dependency did not signal within `DEP_TIMEOUT_NS`.
    pub dep_timeouts: u64,
}

pub struct ClQueue {
    pending: VecDeque<ClJob>,
    run: Option<Running>,
    retired: VecDeque<ClJob>,
    chunks: Vec<u32>,
    pub stats: Stats,
    /// Registers sampled at the last hang, before the reset: CT0CS, CT0CA, CT0RA, CT1CA, CT1RA,
    /// core INT_STS, hub INT_MSK_STS, MMU_CTL, MMU_VIO_ID, MMU_VIO_ADDR (diagnostics only).
    pub hang_regs: [u32; 12],
    /// Page table in `MMU_PT_PA_BASE` (0 = the kernel one: boot, after every reset).
    cur_pt: u64,
    /// Since when the head of the pipeline waits for a dependency (0 = it does not).
    dep_since: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushError {
    Full,
}

/// Polls `f` until it returns true, bounded by time and by an iteration cap (a frozen clock ends).
pub fn poll_until(env: &dyn QueueEnv, mut f: impl FnMut() -> bool) -> bool {
    let t0 = env.now_ns();
    let mut i = 0u32;
    loop {
        if f() { return true; }
        i += 1;
        if i >= POLL_MAX_ITERS || env.now_ns().wrapping_sub(t0) >= POLL_TIMEOUT_NS { return f(); }
        core::hint::spin_loop();
    }
}

/// `v3d_invalidate_caches` on 7.1 (L3 and L2C are no-ops): L2T flush, then the slice caches.
pub fn invalidate_caches(regs: &dyn V3dRegs) {
    regs.core_w(CTL_L2TCACTL, L2TCACTL_L2TFLS | (L2TCACTL_FLM_FLUSH << L2TCACTL_FLM_SHIFT));
    regs.core_w(CTL_SLCACTL, SLCACTL_INVALIDATE_ALL);
}

/// `v3d_clean_caches`: TMU write-combiner flush, then an L2T clean. False on a timeout.
pub fn clean_caches(regs: &dyn V3dRegs, env: &dyn QueueEnv) -> bool {
    regs.core_w(CTL_L2TCACTL, L2TCACTL_TMUWCF);
    let a = poll_until(env, || regs.core_r(CTL_L2TCACTL) & L2TCACTL_TMUWCF == 0);
    regs.core_w(CTL_L2TCACTL, L2TCACTL_L2TFLS | (L2TCACTL_FLM_CLEAN << L2TCACTL_FLM_SHIFT));
    let b = poll_until(env, || regs.core_r(CTL_L2TCACTL) & L2TCACTL_L2TFLS == 0);
    a && b
}

/// GPU reset after a hang (Linux `v3d_reset`, 7.1 flavour): stop the GMP and let outstanding AXI
/// traffic drain, SMS reset, then the core's L2T range and the caller's MMU/IRQ re-init.
/// Returns false if any bounded step timed out (the block is then best-effort).
pub fn reset_gpu(regs: &dyn V3dRegs, env: &dyn QueueEnv) -> bool {
    regs.hub_w(GMP_CFG, GMP_CFG_STOP_REQ);
    let gmp = poll_until(env, || regs.hub_r(GMP_STATUS) & GMP_STATUS_BUSY == 0);
    regs.sms_w(SMS_REE_CS, SMS_STATE_RESET_REQ);
    let sms = poll_until(env, || {
        let s = sms_state(regs.sms_r(SMS_REE_CS));
        s != SMS_STATE_ISOLATING_FOR_RESET && s != SMS_STATE_RESETTING
    });
    regs.core_w(CTL_L2TFLSTA, 0);
    regs.core_w(CTL_L2TFLEND, !0);
    let re = env.reinit(regs);
    gmp && sms && re
}

impl ClQueue {
    pub const fn new() -> Self {
        ClQueue { hang_regs: [0; 12], pending: VecDeque::new(), run: None, retired: VecDeque::new(), chunks: Vec::new(), stats: Stats {
            submitted: 0, completed: 0, bin_done: 0, render_done: 0, outomem: 0, overflow_fail: 0,
            timeouts: 0, resets: 0, reset_fail: 0, clean_fail: 0, stray_irq: 0, tfu_done: 0, csd_done: 0, switches: 0, switch_fail: 0,
            dep_timeouts: 0 },
            cur_pt: 0, dep_since: 0 }
    }

    pub fn cur_pt(&self) -> u64 { self.cur_pt }
    pub fn set_cur_pt(&mut self, pt: u64) { self.cur_pt = pt; }

    /// Phase of the job on the hardware right now (hang diagnostics).
    pub fn running_phase(&self) -> Option<Phase> { self.run.as_ref().map(|r| r.phase) }

    /// Task context, once: reserves the rings so interrupt-time work never allocates.
    pub fn reserve(&mut self) {
        self.pending.reserve(MAX_JOBS);
        self.retired.reserve(MAX_JOBS + 1);
        self.chunks.reserve(MAX_CHUNKS);
    }

    pub fn has_space(&self) -> bool {
        self.pending.len() + self.retired.len() + (self.run.is_some() as usize) < MAX_JOBS
    }
    pub fn idle(&self) -> bool { self.run.is_none() && self.pending.is_empty() }
    pub fn phase(&self) -> Option<Phase> { self.run.as_ref().map(|r| r.phase) }
    pub fn free_chunks(&self) -> usize { self.chunks.len() }

    /// Task context: adds an overflow chunk (already GPU-mapped at `va`) to the pool.
    pub fn add_chunk(&mut self, va: u32) -> bool {
        if self.chunks.len() >= MAX_CHUNKS { return false; }
        self.chunks.push(va);
        true
    }

    /// Task context: queues a job (call `service` afterwards to start it).
    pub fn push(&mut self, mut job: ClJob) -> Result<(), PushError> {
        if !self.has_space() { return Err(PushError::Full); }
        job.overflow.reserve(MAX_OVERFLOW_PER_JOB);
        job.ok = true;
        self.pending.push_back(job);
        self.stats.submitted += 1;
        Ok(())
    }

    /// Task context: one completed job whose BO references can now be released.
    pub fn take_retired(&mut self) -> Option<ClJob> { self.retired.pop_front() }

    /// Interrupt bits (core `INT_STS`, already acked) and/or a plain kick: advance the pipeline.
    pub fn service(&mut self, regs: &dyn V3dRegs, env: &dyn QueueEnv, bits: u32) {
        if bits & INT_OUTOMEM != 0 { self.on_outomem(regs); }
        if bits & INT_FLDONE != 0 {
            match self.run.as_mut() {
                Some(r) if r.phase == Phase::Bin => { r.phase = Phase::WaitRender; self.stats.bin_done += 1; }
                _ => self.stats.stray_irq += 1,
            }
        }
        if bits & INT_FRDONE != 0 {
            match self.run.as_ref() {
                Some(r) if r.phase == Phase::Render => { self.stats.render_done += 1; self.finish(regs, env, true); }
                _ => self.stats.stray_irq += 1,
            }
        }
        if bits & EV_TFU_DONE != 0 {
            match self.run.as_ref() {
                Some(r) if r.phase == Phase::Tfu => { self.stats.tfu_done += 1; self.finish(regs, env, true); }
                _ => self.stats.stray_irq += 1,
            }
        }
        if bits & INT_CSDDONE_71 != 0 {
            match self.run.as_ref() {
                Some(r) if r.phase == Phase::Csd => { self.stats.csd_done += 1; self.finish(regs, env, true); }
                _ => self.stats.stray_irq += 1,
            }
        }
        self.pump(regs, env);
    }

    /// Periodic (tick): the hang check, plus a dependency re-check for a waiting job.
    pub fn tick(&mut self, regs: &dyn V3dRegs, env: &dyn QueueEnv) {
        let now = env.now_ns();
        let hung = match self.run.as_mut() {
            // TFU has no progress register (Linux resets on the first timeout).
            Some(r) if r.phase == Phase::Tfu && now >= r.deadline => true,
            Some(r) if r.phase != Phase::WaitRender && now >= r.deadline => {
                let (ca, ra) = match r.phase {
                    Phase::Bin => (regs.core_r(CLE_CT0CA), regs.core_r(CLE_CT0RA)),
                    Phase::Csd => (regs.core_r(CSD_CURRENT_CFG4), r.ra),
                    _ => (regs.core_r(CLE_CT1CA), regs.core_r(CLE_CT1RA)),
                };
                if ca != r.ca || ra != r.ra {
                    r.ca = ca;
                    r.ra = ra;
                    r.deadline = now + HANG_TIMEOUT_NS;
                    false
                } else {
                    true
                }
            }
            _ => false,
        };
        if hung {
            self.hang_regs = [regs.core_r(CLE_CT0CS), regs.core_r(CLE_CT0CA), regs.core_r(CLE_CT0RA),
                regs.core_r(CLE_CT1CA), regs.core_r(CLE_CT1RA), regs.core_r(CTL_INT_STS),
                regs.hub_r(HUB_INT_MSK_STS), regs.hub_r(0x1200), regs.hub_r(MMU_VIO_ID), regs.hub_r(MMU_VIO_ADDR),
                regs.core_r(CTL_INT_MSK_STS), regs.hub_r(CTL_INT_STS)];
            self.stats.timeouts += 1;
            self.reset(regs, env);
        }
        self.pump(regs, env);
        if self.dep_since != 0 && env.now_ns().wrapping_sub(self.dep_since) >= DEP_TIMEOUT_NS {
            self.fail_waiting(regs, env);
            self.pump(regs, env);
        }
    }

    /// `pump` left the head job waiting for a dependency (`dep_since` is set): the job fails. The
    /// GPU is idle, and what the job's bin half wrote is used by nothing else: no reset.
    fn fail_waiting(&mut self, regs: &dyn V3dRegs, env: &dyn QueueEnv) {
        self.dep_since = 0;
        if self.run.is_none() {
            let job = match self.pending.pop_front() { Some(j) => j, None => return };
            self.run = Some(Running { job, phase: Phase::WaitRender, deadline: 0, ca: 0, ra: 0 });
        }
        self.stats.dep_timeouts += 1;
        self.finish(regs, env, false);
    }

    /// The head job waits for a dependency: remember since when.
    fn note_wait(&mut self, env: &dyn QueueEnv) {
        if self.dep_since == 0 { self.dep_since = env.now_ns().max(1); }
    }

    /// Kills the running job (fence signalled, `ok = false`) and resets the GPU.
    pub fn reset(&mut self, regs: &dyn V3dRegs, env: &dyn QueueEnv) {
        if !reset_gpu(regs, env) { self.stats.reset_fail += 1; }
        // `reinit` programs the kernel table.
        self.cur_pt = 0;
        self.stats.resets += 1;
        if self.run.is_some() { self.finish(regs, env, false); }
    }

    fn on_outomem(&mut self, regs: &dyn V3dRegs) {
        self.stats.outomem += 1;
        let r = match self.run.as_mut() {
            Some(r) if r.phase == Phase::Bin => r,
            _ => { self.stats.stray_irq += 1; return; }
        };
        // Capacity was reserved at push: never grow (allocate) here.
        if r.job.overflow.len() >= r.job.overflow.capacity() {
            self.stats.overflow_fail += 1;
            return;
        }
        match self.chunks.pop() {
            Some(va) => {
                r.job.overflow.push(va);
                regs.core_w(PTB_BPOA, va);
                regs.core_w(PTB_BPOS, OVERFLOW_BYTES);
            }
            // Nothing to give: the binner stalls and the hang timer resets it.
            None => self.stats.overflow_fail += 1,
        }
    }

    fn deps_done(env: &dyn QueueEnv, deps: &[u64]) -> bool { deps.iter().all(|&f| env.fence_done(f)) }

    fn arm(&mut self, regs: &dyn V3dRegs, env: &dyn QueueEnv, phase: Phase) {
        let r = self.run.as_mut().unwrap();
        let j = &r.job;
        if let (Phase::Tfu, JobKind::Tfu(t)) = (phase, &j.kind) {
            // Linux `v3d_tfu_job_run` order; ICFG last starts the conversion.
            regs.hub_w(TFU_IIA, t.iia);
            regs.hub_w(TFU_IIS, t.iis);
            regs.hub_w(TFU_ICA, t.ica);
            regs.hub_w(TFU_IUA, t.iua);
            regs.hub_w(TFU_IOA, t.ioa);
            regs.hub_w(TFU_IOC, t.ioc);
            regs.hub_w(TFU_IOS, t.ios);
            regs.hub_w(TFU_COEF0, t.coef[0]);
            regs.hub_w(TFU_COEF1, t.coef[1]);
            regs.hub_w(TFU_COEF2, t.coef[2]);
            regs.hub_w(TFU_COEF3, t.coef[3]);
            regs.hub_w(TFU_ICFG, t.icfg | TFU_ICFG_IOC);
        } else if let (Phase::Csd, JobKind::Csd(c)) = (phase, &j.kind) {
            invalidate_caches(regs);
            for i in 1..=6 { regs.core_w(csd_queued_cfg(i), c[i as usize]); }
            regs.core_w(CSD_QUEUED_CFG7, 0);
            regs.core_w(CSD_QUEUED_CFG0, c[0]);
        } else if phase == Phase::Bin {
            invalidate_caches(regs);
            // Drop the previous job's overflow so the binner cannot reuse it.
            regs.core_w(PTB_BPOS, 0);
            if j.qma != 0 {
                regs.core_w(CLE_CT0QMA, j.qma);
                regs.core_w(CLE_CT0QMS, j.qms);
            }
            if j.qts != 0 { regs.core_w(CLE_CT0QTS, CLE_CT0QTS_ENABLE | j.qts); }
            regs.core_w(CLE_CT0QBA, j.bcl_start);
            regs.core_w(CLE_CT0QEA, j.bcl_end);
        } else {
            invalidate_caches(regs);
            regs.core_w(CLE_CT1QBA, j.rcl_start);
            regs.core_w(CLE_CT1QEA, j.rcl_end);
        }
        r.phase = phase;
        r.deadline = env.now_ns() + HANG_TIMEOUT_NS;
        r.ca = 0;
        r.ra = 0;
    }

    /// Before the first phase of the head job: if it belongs to another client than the table
    /// the MMU holds, switch tables (the GPU is idle: one job in flight).
    fn switch_for_head(&mut self, regs: &dyn V3dRegs, env: &dyn QueueEnv) -> Switch {
        let want = match self.pending.front() { Some(j) => j.ctx.pt_pa, None => return Switch::Done };
        if want == self.cur_pt { return Switch::Done; }
        match env.switch_pt(regs, want) {
            Switch::Done => { self.cur_pt = want; self.stats.switches += 1; Switch::Done }
            Switch::Busy => Switch::Busy,
            Switch::Failed => { self.stats.switch_fail += 1; Switch::Failed }
        }
    }

    /// The switch failed: the head job is NOT started. Its fence signals failed and the GPU is
    /// reset back to the kernel table.
    fn fail_head(&mut self, regs: &dyn V3dRegs, env: &dyn QueueEnv) {
        let job = self.pending.pop_front().unwrap();
        self.run = Some(Running { job, phase: Phase::WaitRender, deadline: 0, ca: 0, ra: 0 });
        self.reset(regs, env);
    }

    fn pump(&mut self, regs: &dyn V3dRegs, env: &dyn QueueEnv) {
        loop {
            match self.run.as_ref().map(|r| r.phase) {
                Some(Phase::WaitRender) => {
                    let r = self.run.as_ref().unwrap();
                    // With no bin job the in_sync_bcl dependencies gate the render job instead.
                    let ready = Self::deps_done(env, &r.job.render_deps)
                        && (r.job.has_bin() || Self::deps_done(env, &r.job.bin_deps));
                    if !ready { self.note_wait(env); return; }
                    self.dep_since = 0;
                    if !r.job.has_render() {
                        self.finish(regs, env, true);
                        continue;
                    }
                    self.arm(regs, env, Phase::Render);
                    return;
                }
                Some(_) => return,
                None => {
                    let head = match self.pending.front() { Some(j) => j, None => return };
                    if head.kind != JobKind::Cl {
                        if !Self::deps_done(env, &head.bin_deps) { self.note_wait(env); return; }
                        self.dep_since = 0;
                        match self.switch_for_head(regs, env) {
                            Switch::Busy => return,
                            Switch::Failed => { self.fail_head(regs, env); continue; }
                            Switch::Done => {}
                        }
                        let job = self.pending.pop_front().unwrap();
                        let (phase, start) = match job.kind {
                            JobKind::Tfu(_) => (Phase::Tfu, true),
                            JobKind::Csd(c) => (Phase::Csd, csd_has_work(&c)),
                            JobKind::Cl => unreachable!(),
                        };
                        self.run = Some(Running { job, phase, deadline: 0, ca: 0, ra: 0 });
                        if start {
                            self.arm(regs, env, phase);
                            return;
                        }
                        // An empty dispatch: nothing to start, the clean still runs.
                        self.finish(regs, env, true);
                        continue;
                    }
                    if head.has_bin() && !Self::deps_done(env, &head.bin_deps) { self.note_wait(env); return; }
                    self.dep_since = 0;
                    match self.switch_for_head(regs, env) {
                        Switch::Busy => return,
                        Switch::Failed => { self.fail_head(regs, env); continue; }
                        Switch::Done => {}
                    }
                    let job = self.pending.pop_front().unwrap();
                    let bin = job.has_bin();
                    self.run = Some(Running { job, phase: Phase::WaitRender, deadline: 0, ca: 0, ra: 0 });
                    if bin {
                        self.arm(regs, env, Phase::Bin);
                        return;
                    }
                }
            }
        }
    }

    fn finish(&mut self, regs: &dyn V3dRegs, env: &dyn QueueEnv, ok: bool) {
        let mut r = self.run.take().unwrap();
        // Clean after every CSD job (Linux queues a CACHE_CLEAN job behind each one).
        let clean = r.job.flush_cache || matches!(r.job.kind, JobKind::Csd(_));
        if ok && clean && !clean_caches(regs, env) {
            self.stats.clean_fail += 1;
            r.job.ok = false;
        }
        if !ok { r.job.ok = false; }
        // Overflow chunks go back to the pool (capacity reserved: no allocation).
        while let Some(va) = r.job.overflow.pop() {
            if self.chunks.len() < self.chunks.capacity() { self.chunks.push(va); }
        }
        let fence = r.job.fence;
        self.stats.completed += 1;
        if self.retired.len() < self.retired.capacity() {
            self.retired.push_back(r.job);
        } else {
            // Unreachable with `has_space`; leak rather than allocate or free in IRQ context.
            core::mem::forget(r.job);
        }
        env.signal(fence);
    }
}
