//! V3D 7.1 job queue (openbugs #98 phases C + D): bin (CT0) + render (CT1) control-list jobs, TFU
//! jobs and CSD (compute) jobs share ONE pipeline: one job in flight across all of them. The cost
//! is no TFU/CSD overlap with bin/render (a throughput item, like bin/render overlap).
//!
//! ORDER, as Linux's drm_sched: the jobs of one client run in submission order; a job whose
//! dependencies have not signalled does not occupy the pipeline, the oldest ready job of another
//! client runs instead. Jobs of different clients that name the same BO keep their order (Linux:
//! the implicit fences of the BO), so the last fence of a BO still says when it is idle. A job only
//! ever waits for older jobs and for fences of other producers, so nothing waits in a circle.
//! Fences may therefore retire out of order (`syncobj_core::SeqFences`).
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
//!   SMS reset, re-init) and the job's fence signals with the job marked failed. As in Linux only this
//!   job is lost: its client's queued jobs run after the reset, those that waited for its fence too.
//! - dependency: a job that is its client's next one and whose in-fences from outside this queue have
//!   not signalled `DEP_TIMEOUT_NS` after its submit fails (fence signalled, no reset: nothing of it
//!   runs on the GPU). Linux has no such limit; it keeps a client's BOs and page table from staying forever.
//!   The jobs the same client has queued by then fail with it (`drop_client`): hundreds that give up
//!   one after the other would hold up every client that shares a BO with them.
//! - a job whose bin half is done and whose render half waits is set aside when another job is
//!   ready. One at a time: it keeps the overflow chunks its bin half was given.
use super::ctx::CtxRef;
use super::regs::*;
use super::timing::{JobTimes, Timing};
use alloc::collections::VecDeque;
use alloc::vec::Vec;

pub const HANG_TIMEOUT_NS: u64 = 500_000_000;
/// How long after its submit a client's next job may still wait for a dependency from outside the queue.
pub const DEP_TIMEOUT_NS: u64 = 10_000_000_000;
/// The least time such a wait gets, however long the job had to wait for older jobs before: the fence may
/// come from work that itself waited for one of them.
pub const DEP_GRACE_NS: u64 = 1_000_000_000;
/// Hub TFUC, remapped into the core-bit word `service` takes (core INT bits stop at bit 6).
pub const EV_TFU_DONE: u32 = 1 << 31;
pub const OVERFLOW_BYTES: u32 = 256 * 1024;
/// Jobs queued + retired-but-not-reaped; the submit path waits for space beyond this.
/// Linux queues without a limit; half of this for one client is far more than a program keeps in flight.
pub const MAX_JOBS: usize = 512;
/// BOs named by all unfinished jobs together; the submit path waits for room beyond this. `push` compares
/// a new job's with those of the other clients under the queue's lock, so this bounds the time it takes
/// (and the BO references that the queue holds).
pub const MAX_KEYS: usize = 64 * 1024;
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
    /// Signals the job's fence (not necessarily in submission order).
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

/// A set of unfinished jobs, by `ClJob::id`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct JobSet([u64; MAX_JOBS / 64]);
const _: () = assert!(MAX_JOBS % 64 == 0 && MAX_JOBS <= 1 << 16);

impl JobSet {
    pub const EMPTY: JobSet = JobSet([0; MAX_JOBS / 64]);
    pub fn is_empty(&self) -> bool { self.0.iter().all(|w| *w == 0) }
    fn insert(&mut self, id: u16) { self.0[id as usize / 64] |= 1 << (id % 64); }
    fn remove_all(&mut self, o: &JobSet) { for (a, b) in self.0.iter_mut().zip(o.0) { *a &= !b; } }
    fn remove(&mut self, id: u16) { self.0[id as usize / 64] &= !(1 << (id % 64)); }
    /// The lowest id that is not in the set.
    fn first_free(&self) -> Option<u16> {
        self.0.iter().enumerate().find(|(_, w)| **w != !0).map(|(i, w)| (i * 64) as u16 + w.trailing_ones() as u16)
    }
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
    /// What names the job's BOs across clients, sorted.
    pub keys: Vec<u64>,
    /// Set by `push`: this job's number among the unfinished ones, and those that must finish first.
    pub id: u16,
    pub after: JobSet,
    /// The bin half ran.
    pub bin_done: bool,
    /// Since when the job waits for a fence from outside the queue (0 = it does not).
    pub wait_since: u64,
    /// When the queue first saw the job (0 = not yet).
    pub queued_at: u64,
    /// The submitting process and when the halves ran (`/proc/leandros_v3d`).
    pub client: u32,
    pub times: JobTimes,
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
    /// Queued jobs failed because an earlier one of their client waited too long for a dependency.
    pub dropped: u64,
    /// Jobs started while an older one waited for a dependency.
    pub overtakes: u64,
}

pub struct ClQueue {
    pending: VecDeque<ClJob>,
    run: Option<Running>,
    retired: VecDeque<ClJob>,
    chunks: Vec<u32>,
    pub stats: Stats,
    pub timing: Timing,
    /// Registers sampled at the last hang, before the reset: CT0CS, CT0CA, CT0RA, CT1CA, CT1RA,
    /// core INT_STS, hub INT_MSK_STS, MMU_CTL, MMU_VIO_ID, MMU_VIO_ADDR (diagnostics only).
    pub hang_regs: [u32; 12],
    /// Page table in `MMU_PT_PA_BASE` (0 = the kernel one: boot, after every reset).
    cur_pt: u64,
    /// The unfinished jobs.
    live: JobSet,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushError {
    Full,
}

/// Do two sorted lists have an element in common?
fn intersect(a: &[u64], b: &[u64]) -> bool {
    let (s, l) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    if l.len() / 8 > s.len() { return s.iter().any(|k| l.binary_search(k).is_ok()); }
    let (mut i, mut j) = (0, 0);
    while i < s.len() && j < l.len() {
        if s[i] == l[j] { return true; }
        if s[i] < l[j] { i += 1 } else { j += 1 }
    }
    false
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
            dep_timeouts: 0, dropped: 0, overtakes: 0 },
            timing: Timing::new(), cur_pt: 0, live: JobSet::EMPTY }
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
    /// Whether the client of `ctx` may queue one more job: it may hold as many unfinished jobs as there
    /// are free places, so whoever comes next always finds one.
    pub fn has_space_for(&self, ctx: &CtxRef) -> bool {
        let own = self.unfinished().filter(|j| j.ctx == *ctx).count();
        self.has_space() && own < MAX_JOBS - self.pending.len() - self.retired.len() - self.run.is_some() as usize
    }
    /// `has_space_for` the client of `job`, and room for the BOs it names by the same rule: a client may
    /// name as many as the others leave free.
    pub fn has_room_for(&self, job: &ClJob) -> bool {
        let all: usize = self.unfinished().map(|j| j.keys.len()).sum();
        let own: usize = self.unfinished().filter(|j| j.ctx == job.ctx).map(|j| j.keys.len()).sum();
        self.has_space_for(&job.ctx) && own + job.keys.len() <= MAX_KEYS.saturating_sub(all)
    }
    fn unfinished(&self) -> impl Iterator<Item = &ClJob> { self.run.iter().map(|r| &r.job).chain(self.pending.iter()) }
    pub fn idle(&self) -> bool { self.run.is_none() && self.pending.is_empty() }
    pub fn phase(&self) -> Option<Phase> { self.run.as_ref().map(|r| r.phase) }
    pub fn free_chunks(&self) -> usize { self.chunks.len() }

    /// Task context: adds an overflow chunk (already GPU-mapped at `va`) to the pool.
    pub fn add_chunk(&mut self, va: u32) -> bool {
        if self.chunks.len() >= MAX_CHUNKS { return false; }
        self.chunks.push(va);
        true
    }

    /// Task context: queues a job (call `service` afterwards to start it). Its fence is newer than that of
    /// every job pushed before, so `pending` is sorted by fence.
    pub fn push(&mut self, mut job: ClJob) -> Result<(), PushError> {
        if !self.has_space() { return Err(PushError::Full); }
        job.overflow.reserve(MAX_OVERFLOW_PER_JOB);
        job.ok = true;
        // At most `MAX_JOBS` - 1 others are unfinished, so a number is free.
        let Some(id) = self.live.first_free() else { return Err(PushError::Full) };
        job.id = id;
        job.after = JobSet::EMPTY;
        for j in self.unfinished().filter(|j| j.ctx == job.ctx || intersect(&j.keys, &job.keys)) { job.after.insert(j.id); }
        (job.bin_done, job.wait_since, job.queued_at, job.times) = (false, 0, 0, JobTimes::default());
        self.live.insert(id);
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
                Some(r) if r.phase == Phase::Bin => {
                    self.timing.ended(&mut r.job, Phase::Bin, env.now_ns());
                    r.phase = Phase::WaitRender; r.job.bin_done = true; self.stats.bin_done += 1;
                }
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
        let now = env.now_ns();
        let due = |j: &ClJob| j.wait_since != 0 && now.saturating_sub(j.queued_at) >= DEP_TIMEOUT_NS
            && now.saturating_sub(j.wait_since) >= DEP_GRACE_NS;
        let mut failed = false;
        // The GPU did nothing for these jobs that anything else uses: no reset.
        if let Some(ctx) = self.run.as_ref().filter(|r| r.phase == Phase::WaitRender && due(&r.job)).map(|r| r.job.ctx) {
            self.stats.dep_timeouts += 1;
            self.finish(regs, env, false);
            self.drop_client(regs, env, ctx);
            failed = true;
        }
        while let Some(i) = self.pending.iter().position(due) {
            let Some(job) = self.pending.remove(i) else { break };
            self.stats.dep_timeouts += 1;
            let ctx = job.ctx;
            self.finish_job(regs, env, job, false);
            self.drop_client(regs, env, ctx);
            failed = true;
        }
        if failed { self.pump(regs, env); }
    }

    /// A job of `ctx` gave up waiting: what the client has queued behind it fails with it, in order.
    /// What it submits from now on runs. Without page tables per client every job has the kernel's context
    /// and nobody can tell whose it is: then the others stay.
    fn drop_client(&mut self, regs: &dyn V3dRegs, env: &dyn QueueEnv, ctx: CtxRef) {
        if ctx.is_kernel() { return; }
        let mut gone = JobSet::EMPTY;
        for j in self.pending.iter().filter(|j| j.ctx == ctx) { gone.insert(j.id); }
        if gone.is_empty() { return; }
        for j in self.pending.iter_mut() { j.after.remove_all(&gone); }
        self.live.remove_all(&gone);
        // Once around the ring: the others keep their order, nothing allocates.
        for _ in 0..self.pending.len() {
            let Some(job) = self.pending.pop_front() else { break };
            if job.ctx != ctx { self.pending.push_back(job); continue; }
            self.stats.dropped += 1;
            self.retire(regs, env, job, false);
        }
    }

    /// Starts and stops the dependency clocks of the jobs that are not running. A fence of a job in this
    /// queue always signals and does not count.
    fn note_waits(&mut self, env: &dyn QueueEnv) {
        if self.pending.is_empty() && self.phase() != Some(Phase::WaitRender) { return; }
        let clock = |old: u64, blocked: bool| if !blocked { 0 } else if old == 0 { env.now_ns().max(1) } else { old };
        if let Some(r) = self.run.as_ref().filter(|r| r.phase == Phase::WaitRender) {
            let new = clock(r.job.wait_since, self.blocked_outside(env, &r.job));
            if let Some(r) = self.run.as_mut() { r.job.wait_since = new; }
        }
        for i in 0..self.pending.len() {
            if !self.pending[i].after.is_empty() { continue; }
            let new = clock(self.pending[i].wait_since, self.blocked_outside(env, &self.pending[i]));
            self.pending[i].wait_since = new;
        }
    }

    /// Does the half that `j` is waiting to start wait for a fence that no job of this queue signals?
    fn blocked_outside(&self, env: &dyn QueueEnv, j: &ClJob) -> bool {
        let own = |f: u64| self.run.as_ref().map_or(false, |r| r.job.fence == f)
            || self.pending.binary_search_by_key(&f, |p| p.fence).is_ok();
        let outside = |deps: &[u64]| deps.iter().any(|&f| !env.fence_done(f) && !own(f));
        if j.has_bin() && !j.bin_done { outside(&j.bin_deps) } else { outside(&j.render_deps) || (!j.has_bin() && outside(&j.bin_deps)) }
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
        let now = env.now_ns();
        r.deadline = now + HANG_TIMEOUT_NS;
        self.timing.started(&mut r.job, phase, now);
        r.ca = 0;
        r.ra = 0;
    }

    /// Before job `i` starts: if it belongs to another client than the table the MMU holds, switch
    /// tables (the GPU is idle: one job in flight).
    fn switch_for(&mut self, i: usize, regs: &dyn V3dRegs, env: &dyn QueueEnv) -> Switch {
        let want = match self.pending.get(i) { Some(j) => j.ctx.pt_pa, None => return Switch::Done };
        if want == self.cur_pt { return Switch::Done; }
        match env.switch_pt(regs, want) {
            Switch::Done => { self.cur_pt = want; self.stats.switches += 1; Switch::Done }
            Switch::Busy => Switch::Busy,
            Switch::Failed => { self.stats.switch_fail += 1; Switch::Failed }
        }
    }

    /// The oldest job that can start now, if any.
    fn next_ready(&self, env: &dyn QueueEnv) -> Option<usize> {
        let aside = self.phase() == Some(Phase::WaitRender) || self.pending.iter().any(|j| j.bin_done);
        self.pending.iter().position(|j| {
            if !j.after.is_empty() { return false; }
            if j.bin_done { return Self::deps_done(env, &j.render_deps); }
            if !Self::deps_done(env, &j.bin_deps) { return false; }
            // A bin half may run ahead of its render half's dependencies, if the job can then be set aside.
            j.kind != JobKind::Cl || (j.has_bin() && !aside) || Self::deps_done(env, &j.render_deps)
        })
    }

    /// The job whose render half waits makes room: back to its place among the pending ones. Capacity was
    /// reserved for every job (`has_space`), nothing allocates.
    fn set_aside(&mut self) {
        let Some(r) = self.run.take() else { return };
        let at = self.pending.iter().position(|j| j.fence > r.job.fence).unwrap_or(self.pending.len());
        self.pending.insert(at, r.job);
    }

    fn pump(&mut self, regs: &dyn V3dRegs, env: &dyn QueueEnv) {
        // Jobs come in at the back, and `push` is followed by a kick: this is the time of the submit.
        for j in self.pending.iter_mut().rev() {
            if j.queued_at != 0 { break; }
            j.queued_at = env.now_ns().max(1);
        }
        self.advance(regs, env);
        self.note_waits(env);
    }

    fn advance(&mut self, regs: &dyn V3dRegs, env: &dyn QueueEnv) {
        loop {
            match self.run.as_ref().map(|r| r.phase) {
                Some(Phase::WaitRender) => {
                    let r = self.run.as_ref().unwrap();
                    // With no bin job the in_sync_bcl dependencies gate the render job instead.
                    let ready = Self::deps_done(env, &r.job.render_deps)
                        && (r.job.has_bin() || Self::deps_done(env, &r.job.bin_deps));
                    if !ready {
                        if self.next_ready(env).is_none() { return; }
                        self.set_aside();
                        continue;
                    }
                    if !r.job.has_render() {
                        self.finish(regs, env, true);
                        continue;
                    }
                    self.arm(regs, env, Phase::Render);
                    return;
                }
                Some(_) => return,
                None => {
                    let Some(i) = self.next_ready(env) else { return };
                    let switched = self.switch_for(i, regs, env);
                    if switched == Switch::Busy { return; }
                    let Some(mut job) = self.pending.remove(i) else { return };
                    job.wait_since = 0;
                    if i != 0 { self.stats.overtakes += 1; }
                    let (phase, start) = match job.kind {
                        JobKind::Tfu(_) => (Phase::Tfu, true),
                        JobKind::Csd(c) => (Phase::Csd, csd_has_work(&c)),
                        JobKind::Cl => (Phase::WaitRender, false),
                    };
                    let bin = job.has_bin() && !job.bin_done;
                    self.run = Some(Running { job, phase, deadline: 0, ca: 0, ra: 0 });
                    if switched == Switch::Failed {
                        // The job is NOT started. Its fence signals failed and the GPU is reset back to the
                        // kernel table.
                        self.reset(regs, env);
                    } else if start {
                        self.arm(regs, env, phase);
                        return;
                    } else if phase == Phase::Csd {
                        // An empty dispatch: nothing to start, the clean still runs.
                        self.finish(regs, env, true);
                    } else if bin {
                        self.arm(regs, env, Phase::Bin);
                        return;
                    }
                }
            }
        }
    }

    fn finish(&mut self, regs: &dyn V3dRegs, env: &dyn QueueEnv, ok: bool) {
        let Some(mut r) = self.run.take() else { return };
        // An empty dispatch has no start.
        if r.deadline != 0 { self.timing.ended(&mut r.job, r.phase, env.now_ns()); }
        self.finish_job(regs, env, r.job, ok);
    }

    /// The job is over (`ok` false: failed): whoever waited for it may go, its fence signals.
    fn finish_job(&mut self, regs: &dyn V3dRegs, env: &dyn QueueEnv, job: ClJob, ok: bool) {
        for j in self.pending.iter_mut() { j.after.remove(job.id); }
        self.live.remove(job.id);
        self.retire(regs, env, job, ok);
    }

    /// A job nobody waits for in here any more: give back what it holds, signal its fence.
    fn retire(&mut self, regs: &dyn V3dRegs, env: &dyn QueueEnv, mut job: ClJob, ok: bool) {
        // Clean after every CSD job (Linux queues a CACHE_CLEAN job behind each one).
        let clean = job.flush_cache || matches!(job.kind, JobKind::Csd(_));
        let mut clean_ns = 0;
        if ok && clean {
            let t0 = env.now_ns();
            if !clean_caches(regs, env) {
                self.stats.clean_fail += 1;
                job.ok = false;
            }
            clean_ns = env.now_ns().saturating_sub(t0);
        }
        if !ok { job.ok = false; }
        self.timing.retired(&job, clean_ns);
        // Overflow chunks go back to the pool (capacity reserved: no allocation).
        while let Some(va) = job.overflow.pop() {
            if self.chunks.len() < self.chunks.capacity() { self.chunks.push(va); }
        }
        let fence = job.fence;
        self.stats.completed += 1;
        if self.retired.len() < self.retired.capacity() {
            self.retired.push_back(job);
        } else {
            // Unreachable with `has_space`; leak rather than allocate or free in IRQ context.
            core::mem::forget(job);
        }
        env.signal(fence);
    }
}
