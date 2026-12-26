//! The CL queue against a scripted GPU: start sequences and their order, FLDONE -> render,
//! OUTOMEM overflow, cache clean, dependencies, the hang timer and reset, in-order fences.
use crate::v3d::queue::*;
use crate::v3d::regs::*;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum B { Hub, Core, Sms }

/// Register file + a GPU that is "running" a CT after a write to its QEA. Busy bits
/// (L2TCACTL TMUWCF/L2TFLS) drop after `busy_reads` reads; `stuck` keeps them set forever.
struct Gpu {
    regs: RefCell<HashMap<(u8, u32), u32>>,
    log: RefCell<Vec<(B, u32, u32)>>,
    busy_left: Cell<u32>,
    busy_reads: Cell<u32>,
    stuck: Cell<bool>,
}
impl Gpu {
    fn new() -> Self {
        Gpu { regs: RefCell::new(HashMap::new()), log: RefCell::new(vec![]), busy_left: Cell::new(0), busy_reads: Cell::new(2), stuck: Cell::new(false) }
    }
    fn set(&self, b: u8, off: u32, v: u32) { self.regs.borrow_mut().insert((b, off), v); }
    fn core_writes(&self) -> Vec<(u32, u32)> { self.log.borrow().iter().filter(|w| w.0 == B::Core).map(|w| (w.1, w.2)).collect() }
    fn pos(&self, off: u32) -> Option<usize> { self.log.borrow().iter().position(|w| w.1 == off && w.0 == B::Core) }
    fn wrote(&self, b: B, off: u32) -> bool { self.log.borrow().iter().any(|w| w.0 == b && w.1 == off) }
    fn clear(&self) { self.log.borrow_mut().clear(); }
}
impl V3dRegs for Gpu {
    fn hub_r(&self, off: u32) -> u32 { *self.regs.borrow().get(&(0, off)).unwrap_or(&0) }
    fn hub_w(&self, off: u32, v: u32) { self.log.borrow_mut().push((B::Hub, off, v)); self.set(0, off, v); }
    fn core_r(&self, off: u32) -> u32 {
        let v = *self.regs.borrow().get(&(1, off)).unwrap_or(&0);
        if off == CTL_L2TCACTL {
            if self.stuck.get() { return v; }
            if self.busy_left.get() > 0 { self.busy_left.set(self.busy_left.get() - 1); return v; }
            return 0;
        }
        v
    }
    fn core_w(&self, off: u32, v: u32) {
        self.log.borrow_mut().push((B::Core, off, v));
        if off == CTL_L2TCACTL { self.busy_left.set(self.busy_reads.get()); }
        self.set(1, off, v);
    }
    fn sms_r(&self, off: u32) -> u32 { *self.regs.borrow().get(&(2, off)).unwrap_or(&0) }
    fn sms_w(&self, off: u32, v: u32) { self.log.borrow_mut().push((B::Sms, off, v)); self.set(2, off, v & !0x1f); }
}

struct Env { now: Cell<u64>, done: RefCell<HashSet<u64>>, signalled: RefCell<Vec<u64>>, reinits: Cell<u32> }
impl Env {
    fn new() -> Self { Env { now: Cell::new(1000), done: RefCell::new(HashSet::new()), signalled: RefCell::new(vec![]), reinits: Cell::new(0) } }
    fn adv(&self, ns: u64) { self.now.set(self.now.get() + ns); }
}
impl QueueEnv for Env {
    fn now_ns(&self) -> u64 { self.now.set(self.now.get() + 1); self.now.get() }
    fn fence_done(&self, f: u64) -> bool { self.done.borrow().contains(&f) || self.signalled.borrow().contains(&f) }
    fn signal(&self, f: u64) { self.signalled.borrow_mut().push(f); }
    fn reinit(&self, _r: &dyn V3dRegs) -> bool { self.reinits.set(self.reinits.get() + 1); true }
}

fn q() -> ClQueue { let mut q = ClQueue::new(); q.reserve(); q }
fn job(fence: u64, bin: bool) -> ClJob {
    ClJob { fence, bcl_start: if bin { 0x1000 } else { 0 }, bcl_end: if bin { 0x1100 } else { 0 },
            rcl_start: 0x2000, rcl_end: 0x2200, ..Default::default() }
}

#[test]
fn bin_then_render_order_and_fence() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    let mut j = job(7, true);
    j.qma = 0x5000; j.qms = 0x100; j.qts = 0x6000;
    q.push(j).unwrap();
    q.service(&g, &e, 0);
    assert_eq!(q.phase(), Some(Phase::Bin));
    let w = g.core_writes();
    assert_eq!(w[0], (CTL_L2TCACTL, L2TCACTL_L2TFLS), "L2T flush first");
    assert_eq!(w[1], (CTL_SLCACTL, 0x0F0F_0F0F));
    assert_eq!(w[2], (PTB_BPOS, 0), "previous overflow dropped before the start");
    assert!(w.contains(&(CLE_CT0QMA, 0x5000)) && w.contains(&(CLE_CT0QMS, 0x100)));
    assert!(w.contains(&(CLE_CT0QTS, 0x6000 | CLE_CT0QTS_ENABLE)));
    assert!(g.pos(CLE_CT0QBA).unwrap() < g.pos(CLE_CT0QEA).unwrap());
    assert_eq!(*w.last().unwrap(), (CLE_CT0QEA, 0x1100), "QEA write starts the bin job, last");
    assert!(!g.wrote(B::Core, CLE_CT1QEA));
    g.clear();
    q.service(&g, &e, INT_FLDONE);
    assert_eq!(q.phase(), Some(Phase::Render));
    let w = g.core_writes();
    assert_eq!(w[0].0, CTL_L2TCACTL);
    assert_eq!(&w[w.len() - 2..], &[(CLE_CT1QBA, 0x2000), (CLE_CT1QEA, 0x2200)]);
    assert!(e.signalled.borrow().is_empty());
    q.service(&g, &e, INT_FRDONE);
    assert_eq!(*e.signalled.borrow(), vec![7]);
    assert!(q.idle());
    let r = q.take_retired().unwrap();
    assert!(r.ok && r.fence == 7);
}

#[test]
fn render_only_skips_bin() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    q.push(job(1, false)).unwrap();
    q.service(&g, &e, 0);
    assert_eq!(q.phase(), Some(Phase::Render));
    assert!(!g.wrote(B::Core, CLE_CT0QEA) && !g.wrote(B::Core, PTB_BPOS));
    q.service(&g, &e, INT_FRDONE);
    assert_eq!(*e.signalled.borrow(), vec![1]);
}

#[test]
fn stray_done_bits_do_not_complete() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    q.push(job(1, true)).unwrap();
    q.service(&g, &e, INT_FRDONE); // render not started yet
    assert_eq!(q.phase(), Some(Phase::Bin));
    assert!(e.signalled.borrow().is_empty());
    assert_eq!(q.stats.stray_irq, 1);
}

#[test]
fn jobs_run_one_at_a_time_in_order() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    for f in 1..=3 { q.push(job(f, f != 2)).unwrap(); }
    q.service(&g, &e, 0);
    q.service(&g, &e, INT_FLDONE);
    q.service(&g, &e, INT_FRDONE); // job 1 done; job 2 (render-only) starts
    assert_eq!(q.phase(), Some(Phase::Render));
    q.service(&g, &e, INT_FRDONE); // job 2 done; job 3 bins
    assert_eq!(q.phase(), Some(Phase::Bin));
    q.service(&g, &e, INT_FLDONE);
    q.service(&g, &e, INT_FRDONE);
    assert_eq!(*e.signalled.borrow(), vec![1, 2, 3]);
}

#[test]
fn outomem_hands_out_pool_chunks_and_returns_them() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    assert!(q.add_chunk(0x10_0000) && q.add_chunk(0x14_0000));
    q.push(job(1, true)).unwrap();
    q.service(&g, &e, 0);
    g.clear();
    q.service(&g, &e, INT_OUTOMEM);
    assert_eq!(g.core_writes(), vec![(PTB_BPOA, 0x14_0000), (PTB_BPOS, OVERFLOW_BYTES)]);
    q.service(&g, &e, INT_OUTOMEM);
    assert_eq!(q.free_chunks(), 0);
    g.clear();
    q.service(&g, &e, INT_OUTOMEM); // pool empty: nothing written, counted
    assert!(g.core_writes().is_empty());
    assert_eq!((q.stats.outomem, q.stats.overflow_fail), (3, 1));
    q.service(&g, &e, INT_FLDONE);
    assert_eq!(q.free_chunks(), 0, "chunks stay with the job until render is done");
    q.service(&g, &e, INT_FRDONE);
    assert_eq!(q.free_chunks(), 2);
    assert!(q.take_retired().unwrap().overflow.is_empty());
}

#[test]
fn outomem_outside_bin_is_ignored() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    q.add_chunk(0x10_0000);
    q.push(job(1, false)).unwrap();
    q.service(&g, &e, 0);
    q.service(&g, &e, INT_OUTOMEM);
    assert_eq!(q.free_chunks(), 1);
}

#[test]
fn flush_cache_cleans_before_signal() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    let mut j = job(4, false);
    j.flush_cache = true;
    q.push(j).unwrap();
    q.service(&g, &e, 0);
    g.clear();
    q.service(&g, &e, INT_FRDONE);
    let w = g.core_writes();
    assert_eq!(w, vec![(CTL_L2TCACTL, L2TCACTL_TMUWCF), (CTL_L2TCACTL, L2TCACTL_L2TFLS | (2 << 1))]);
    assert_eq!(*e.signalled.borrow(), vec![4]);
    assert!(q.take_retired().unwrap().ok);
}

#[test]
fn clean_timeout_is_bounded_and_marks_job() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    let mut j = job(4, false);
    j.flush_cache = true;
    q.push(j).unwrap();
    q.service(&g, &e, 0);
    g.stuck.set(true);
    q.service(&g, &e, INT_FRDONE);
    assert_eq!(*e.signalled.borrow(), vec![4], "fence still signals");
    assert_eq!(q.stats.clean_fail, 1);
    assert!(!q.take_retired().unwrap().ok);
}

#[test]
fn dependencies_gate_bin_and_render() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    let mut j = job(10, true);
    j.bin_deps = vec![3];
    j.render_deps = vec![4];
    q.push(j).unwrap();
    q.service(&g, &e, 0);
    assert_eq!(q.phase(), None, "bin waits for fence 3");
    assert!(!g.wrote(B::Core, CLE_CT0QEA));
    e.done.borrow_mut().insert(3);
    q.tick(&g, &e);
    assert_eq!(q.phase(), Some(Phase::Bin));
    q.service(&g, &e, INT_FLDONE);
    assert_eq!(q.phase(), Some(Phase::WaitRender), "render waits for fence 4");
    e.adv(2 * HANG_TIMEOUT_NS);
    q.tick(&g, &e);
    assert_eq!(q.stats.resets, 0, "no hang timer while waiting on a dependency");
    e.done.borrow_mut().insert(4);
    q.tick(&g, &e);
    assert_eq!(q.phase(), Some(Phase::Render));
}

/// The kick of an outside fence is a `service` without interrupt bits: both halves start on it, no tick needed.
#[test]
fn outside_fence_kick_starts_the_waiting_half() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    let mut j = job(10, true);
    j.bin_deps = vec![3];
    j.render_deps = vec![4];
    q.push(j).unwrap();
    q.service(&g, &e, 0);
    assert_eq!(q.phase(), None);
    e.done.borrow_mut().insert(3);
    q.service(&g, &e, 0);
    assert_eq!(q.phase(), Some(Phase::Bin));
    q.service(&g, &e, INT_FLDONE);
    q.service(&g, &e, 0); // some other flip
    assert_eq!(q.phase(), Some(Phase::WaitRender));
    e.done.borrow_mut().insert(4);
    q.service(&g, &e, 0);
    assert_eq!(q.phase(), Some(Phase::Render));
}

#[test]
fn render_only_job_honours_bin_deps() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    let mut j = job(10, false);
    j.bin_deps = vec![3];
    q.push(j).unwrap();
    q.service(&g, &e, 0);
    assert!(!g.wrote(B::Core, CLE_CT1QEA));
    e.done.borrow_mut().insert(3);
    q.service(&g, &e, 0);
    assert!(g.wrote(B::Core, CLE_CT1QEA));
}

#[test]
fn render_dependency_that_never_signals_fails_the_job() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    q.add_chunk(0x10_0000);
    let mut j = job(10, true);
    j.render_deps = vec![4];
    q.push(j).unwrap();
    q.push(job(11, false)).unwrap();
    q.service(&g, &e, 0);
    q.service(&g, &e, INT_OUTOMEM);
    q.service(&g, &e, INT_FLDONE);
    assert_eq!(q.phase(), Some(Phase::WaitRender));
    e.adv(DEP_TIMEOUT_NS - 1000);
    q.tick(&g, &e);
    assert_eq!(q.phase(), Some(Phase::WaitRender), "not yet due");
    g.clear();
    e.adv(2000);
    q.tick(&g, &e);
    assert_eq!((q.stats.dep_timeouts, q.stats.resets, q.stats.timeouts), (1, 0, 0));
    assert_eq!(*e.signalled.borrow(), vec![10], "the fence still signals");
    assert!(!q.take_retired().unwrap().ok);
    assert_eq!(q.free_chunks(), 1, "the overflow chunk is back in the pool");
    assert_eq!(q.phase(), Some(Phase::Render), "the next job runs");
    assert!(g.wrote(B::Core, CLE_CT1QEA));
}

#[test]
fn head_dependency_that_never_signals_fails_only_that_job() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    let (mut a, mut b, mut c) = (job(1, true), tfu_job(2), csd_job(3, 1));
    a.bin_deps = vec![90];
    b.bin_deps = vec![91];
    c.bin_deps = vec![1];
    for j in [a, b, c] { q.push(j).unwrap(); }
    q.service(&g, &e, 0);
    e.adv(DEP_TIMEOUT_NS);
    q.tick(&g, &e);
    assert_eq!(*e.signalled.borrow(), vec![1]);
    // The second job was submitted just as long ago, but is the next one only now: it gets a little time.
    e.adv(DEP_GRACE_NS / 2);
    q.tick(&g, &e);
    assert_eq!(*e.signalled.borrow(), vec![1]);
    e.adv(DEP_GRACE_NS);
    q.tick(&g, &e);
    assert_eq!(*e.signalled.borrow(), vec![1, 2]);
    assert_eq!(q.phase(), Some(Phase::Csd));
    assert_eq!((q.stats.dep_timeouts, q.stats.resets), (2, 0));
}

#[test]
fn a_wait_that_ended_does_not_count_for_the_next_one() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    let mut j = job(10, true);
    j.bin_deps = vec![3];
    j.render_deps = vec![4];
    q.push(j).unwrap();
    q.service(&g, &e, 0);
    e.adv(DEP_TIMEOUT_NS - 1000);
    e.done.borrow_mut().insert(3);
    q.tick(&g, &e);
    q.service(&g, &e, INT_FLDONE);
    e.adv(2000);
    q.tick(&g, &e);
    assert_eq!(q.phase(), Some(Phase::WaitRender));
    assert_eq!(q.stats.dep_timeouts, 0);
}

#[test]
fn hang_without_progress_resets_and_fails_the_job() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    q.push(job(1, true)).unwrap();
    q.push(job(2, false)).unwrap();
    q.service(&g, &e, 0);
    g.set(1, CLE_CT0CA, 0x1040);
    e.adv(HANG_TIMEOUT_NS);
    q.tick(&g, &e); // CA moved since start: progress, timer extended
    assert_eq!(q.stats.resets, 0);
    e.adv(HANG_TIMEOUT_NS - 10);
    q.tick(&g, &e);
    assert_eq!(q.stats.resets, 0, "not yet due");
    g.clear();
    e.adv(20);
    q.tick(&g, &e); // no progress for 500 ms
    assert_eq!((q.stats.timeouts, q.stats.resets, q.stats.reset_fail), (1, 1, 0));
    let hub = g.log.borrow().iter().position(|w| w.0 == B::Hub && w.1 == GMP_CFG && w.2 == GMP_CFG_STOP_REQ).unwrap();
    let sms = g.log.borrow().iter().position(|w| w.0 == B::Sms && w.1 == SMS_REE_CS && w.2 == SMS_STATE_RESET_REQ).unwrap();
    assert!(hub < sms, "GMP stop before the SMS reset");
    assert!(g.wrote(B::Core, CTL_L2TFLEND));
    assert_eq!(e.reinits.get(), 1);
    assert_eq!(*e.signalled.borrow(), vec![1], "the hung job's fence still signals");
    assert!(!q.take_retired().unwrap().ok);
    assert_eq!(q.phase(), Some(Phase::Render), "the next job runs after the reset");
}

#[test]
fn reset_timeouts_are_bounded() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    g.set(0, GMP_STATUS, 0x0100_0000); // writes never drain
    q.push(job(1, false)).unwrap();
    q.service(&g, &e, 0);
    e.adv(HANG_TIMEOUT_NS + 1);
    q.tick(&g, &e);
    assert_eq!((q.stats.resets, q.stats.reset_fail), (1, 1));
    assert_eq!(*e.signalled.borrow(), vec![1]);
}

#[test]
fn queue_capacity_is_enforced() {
    let mut q = q();
    for f in 0..MAX_JOBS as u64 { q.push(job(f + 1, false)).unwrap(); }
    assert_eq!(q.push(job(99, false)).unwrap_err(), PushError::Full);
}

// ── phase D: TFU and CSD jobs ──

fn tfu_job(fence: u64) -> ClJob {
    let t = TfuRegs { icfg: 0x001d_0000, iia: 0x10, iis: 0x20, ica: 0x30, iua: 0x40, ioa: 0x50, ioc: 0x8_6000,
                      ios: 0x0040_0040, coef: [1, 2, 3, 4] };
    ClJob { fence, kind: JobKind::Tfu(t), ..Default::default() }
}
fn csd_job(fence: u64, wgs: u32) -> ClJob {
    let cfg = [wgs << 16, 1 << 16, 1 << 16, 0x33, 0x44, 0x5550, 0x6660];
    ClJob { fence, kind: JobKind::Csd(cfg), ..Default::default() }
}

#[test]
fn tfu_register_sequence_7_1() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    q.push(tfu_job(3)).unwrap();
    q.service(&g, &e, 0);
    assert_eq!(q.phase(), Some(Phase::Tfu));
    let hub: Vec<(u32, u32)> = g.log.borrow().iter().filter(|w| w.0 == B::Hub).map(|w| (w.1, w.2)).collect();
    assert_eq!(hub, vec![
        (0x70c, 0x10), (0x714, 0x20), (0x710, 0x30), (0x718, 0x40), (0x720, 0x50), (0x71c, 0x8_6000),
        (0x724, 0x0040_0040), (0x728, 1), (0x72c, 2), (0x730, 3), (0x734, 4), (0x708, 0x001d_0001),
    ], "Linux v3d_tfu_job_run order, 7.1 offsets (ICA 0x710, IIS 0x714), IOC, ICFG|IOC last");
    assert!(g.core_writes().is_empty(), "TFU touches only the hub");
    q.service(&g, &e, INT_FRDONE); // not ours
    assert!(e.signalled.borrow().is_empty());
    q.service(&g, &e, EV_TFU_DONE);
    assert_eq!(*e.signalled.borrow(), vec![3]);
    assert_eq!(q.stats.tfu_done, 1);
}

#[test]
fn csd_register_sequence_and_clean_after() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    q.push(csd_job(4, 2)).unwrap();
    q.service(&g, &e, 0);
    assert_eq!(q.phase(), Some(Phase::Csd));
    let w = g.core_writes();
    assert_eq!(&w[..2], &[(CTL_L2TCACTL, L2TCACTL_L2TFLS), (CTL_SLCACTL, 0x0F0F_0F0F)], "invalidate first");
    assert_eq!(&w[2..], &[(0x934, 1 << 16), (0x938, 1 << 16), (0x93c, 0x33), (0x940, 0x44), (0x944, 0x5550),
                          (0x948, 0x6660), (0x94c, 0), (0x930, 2 << 16)], "CFG1..6, CFG7=0, CFG0 last");
    g.clear();
    q.service(&g, &e, INT_FLDONE | EV_TFU_DONE); // wrong done bits
    assert!(e.signalled.borrow().is_empty());
    q.service(&g, &e, INT_CSDDONE_71);
    let w = g.core_writes();
    assert_eq!(w[0], (CTL_L2TCACTL, L2TCACTL_TMUWCF), "clean job after the CSD");
    assert_eq!(w[1], (CTL_L2TCACTL, L2TCACTL_L2TFLS | (L2TCACTL_FLM_CLEAN << L2TCACTL_FLM_SHIFT)));
    assert_eq!(*e.signalled.borrow(), vec![4], "fence only after the clean");
}

#[test]
fn csd_clean_timeout_fails_job() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    q.push(csd_job(1, 1)).unwrap();
    q.service(&g, &e, 0);
    g.stuck.set(true);
    q.service(&g, &e, INT_CSDDONE_71);
    assert_eq!(*e.signalled.borrow(), vec![1]);
    assert!(!q.take_retired().unwrap().ok);
    assert_eq!(q.stats.clean_fail, 1);
}

#[test]
fn csd_zero_workgroups_not_dispatched_but_cleaned() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    q.push(csd_job(9, 0)).unwrap();
    q.service(&g, &e, 0);
    assert!(!g.wrote(B::Core, 0x930), "HW reads 0 workgroups as 65536: never start");
    assert!(g.wrote(B::Core, CTL_L2TCACTL));
    assert_eq!(*e.signalled.borrow(), vec![9]);
    assert!(q.idle());
}

#[test]
fn fences_retire_in_order_across_cl_tfu_csd() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    q.push(job(1, true)).unwrap();
    q.push(tfu_job(2)).unwrap();
    q.push(csd_job(3, 1)).unwrap();
    q.push(job(4, false)).unwrap();
    q.service(&g, &e, 0);
    assert_eq!(q.phase(), Some(Phase::Bin));
    assert!(!g.wrote(B::Hub, TFU_ICFG), "TFU waits for the CL job (one job in flight)");
    // Early/stray completions of later queues must not retire anything out of order.
    q.service(&g, &e, EV_TFU_DONE | INT_CSDDONE_71);
    assert!(e.signalled.borrow().is_empty());
    q.service(&g, &e, INT_FLDONE);
    q.service(&g, &e, INT_FRDONE);
    assert_eq!(q.phase(), Some(Phase::Tfu));
    assert!(!g.wrote(B::Core, 0x930));
    q.service(&g, &e, EV_TFU_DONE);
    assert_eq!(q.phase(), Some(Phase::Csd));
    q.service(&g, &e, INT_CSDDONE_71);
    assert_eq!(q.phase(), Some(Phase::Render));
    q.service(&g, &e, INT_FRDONE);
    assert_eq!(*e.signalled.borrow(), vec![1, 2, 3, 4]);
}

#[test]
fn tfu_csd_wait_for_deps() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    let mut t = tfu_job(5);
    t.bin_deps = vec![77];
    q.push(t).unwrap();
    q.service(&g, &e, 0);
    assert_eq!(q.phase(), None);
    assert!(!g.wrote(B::Hub, TFU_ICFG));
    e.done.borrow_mut().insert(77);
    q.tick(&g, &e);
    assert_eq!(q.phase(), Some(Phase::Tfu));
}

#[test]
fn csd_hang_check_uses_batch_counter_and_tfu_resets() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    q.push(csd_job(1, 1)).unwrap();
    q.service(&g, &e, 0);
    g.set(1, CSD_CURRENT_CFG4, 5);
    e.adv(HANG_TIMEOUT_NS + 1);
    q.tick(&g, &e);
    assert_eq!(q.stats.resets, 0, "batch counter moved: progress");
    e.adv(HANG_TIMEOUT_NS + 1);
    q.tick(&g, &e);
    assert_eq!(q.stats.resets, 1, "no progress: reset");
    assert_eq!(*e.signalled.borrow(), vec![1]);
    q.push(tfu_job(2)).unwrap();
    q.service(&g, &e, 0);
    e.adv(HANG_TIMEOUT_NS + 1);
    q.tick(&g, &e);
    assert_eq!(q.stats.resets, 2);
    assert!(!q.take_retired().unwrap().ok && !q.take_retired().unwrap().ok);
}

// ── per-client page tables (lane v3dmmu) ────────────────────────────────────────────────────────

use crate::v3d::ctx::CtxRef;
use crate::v3d::mmu;

const KPA: u64 = 0x0100_0000;
const PA_A: u64 = 0x0110_0000;
const PA_B: u64 = 0x0120_0000;

/// `Env` plus the job-start switch the kernel does through `mmu::switch_to`.
struct SwEnv { inner: Env, busy: Cell<bool>, fail: Cell<bool>, switches: RefCell<Vec<u64>> }
impl SwEnv {
    fn new() -> Self { SwEnv { inner: Env::new(), busy: Cell::new(false), fail: Cell::new(false), switches: RefCell::new(vec![]) } }
}
impl QueueEnv for SwEnv {
    fn now_ns(&self) -> u64 { self.inner.now_ns() }
    fn fence_done(&self, f: u64) -> bool { self.inner.fence_done(f) }
    fn signal(&self, f: u64) { self.inner.signal(f) }
    fn reinit(&self, r: &dyn V3dRegs) -> bool { self.inner.reinit(r) }
    fn switch_pt(&self, regs: &dyn V3dRegs, pt_pa: u64) -> Switch {
        if self.busy.get() { return Switch::Busy; }
        if self.fail.get() { return Switch::Failed; }
        let clock = crate::mock::FakeClock::new();
        match mmu::switch_to(regs, if pt_pa == 0 { KPA } else { pt_pa }, &clock) {
            Ok(()) => { self.switches.borrow_mut().push(pt_pa); Switch::Done }
            Err(_) => Switch::Failed,
        }
    }
}

fn cjob(fence: u64, pa: u64) -> ClJob {
    let mut j = job(fence, false);
    j.ctx = CtxRef { slot: if pa == 0 { 0 } else { 1 }, gen: 1, pt_pa: pa };
    j
}

/// Index in the write log of the n-th write to `off` (any block).
fn nth_write(g: &Gpu, off: u32, n: usize) -> Option<usize> {
    g.log.borrow().iter().enumerate().filter(|(_, w)| w.1 == off).map(|(i, _)| i).nth(n)
}
fn base_writes(g: &Gpu) -> Vec<u32> {
    g.log.borrow().iter().filter(|w| w.0 == B::Hub && w.1 == mmu::MMU_PT_PA_BASE).map(|w| w.2).collect()
}

#[test]
fn page_table_switches_only_when_the_client_changes() {
    let (g, e, mut q) = (Gpu::new(), SwEnv::new(), q());
    // [A, A, B, kernel, B]
    for (f, pa) in [(1, PA_A), (2, PA_A), (3, PA_B), (4, 0), (5, PA_B)] { q.push(cjob(f, pa)).unwrap(); }
    q.service(&g, &e, 0);
    for _ in 0..5 { q.service(&g, &e, INT_FRDONE); }
    assert_eq!(q.stats.completed, 5);
    // Kernel -> A (job 1), A -> B (job 3), B -> kernel (job 4), kernel -> B (job 5): never before job 2.
    assert_eq!(base_writes(&g), vec![(PA_A >> 12) as u32, (PA_B >> 12) as u32, (KPA >> 12) as u32, (PA_B >> 12) as u32]);
    assert_eq!(q.stats.switches, 4);
    // Every switch is barrier + base + MMUC flush + TLB clear, and happens before the job's render start.
    for (n, jobno) in [(0usize, 0usize), (1, 2), (2, 3), (3, 4)] {
        let sw = nth_write(&g, mmu::MMU_PT_PA_BASE, n).unwrap();
        let start = nth_write(&g, CLE_CT1QBA, jobno).unwrap();
        assert!(sw < start, "switch {} before job {}", n, jobno + 1);
        let after: Vec<(B, u32, u32)> = g.log.borrow()[sw + 1..start].iter().filter(|w| w.0 == B::Hub).cloned().collect();
        assert!(after.iter().any(|w| w.1 == mmu::MMUC_CONTROL && w.2 & mmu::MMUC_CONTROL_FLUSH != 0), "MMUC flush");
        assert!(after.iter().any(|w| w.1 == mmu::MMU_CTL && w.2 & mmu::MMU_CTL_TLB_CLEAR != 0), "TLB clear");
    }
}

#[test]
fn tfu_job_runs_under_its_clients_page_table() {
    let (g, e, mut q) = (Gpu::new(), SwEnv::new(), q());
    // [client A TFU, client B TFU]: each switches to its own table before ICFG starts the unit.
    for (f, pa, slot) in [(1, PA_A, 1), (2, PA_B, 2)] {
        let mut j = tfu_job(f);
        j.ctx = CtxRef { slot, gen: 1, pt_pa: pa };
        q.push(j).unwrap();
    }
    q.service(&g, &e, 0);
    q.service(&g, &e, EV_TFU_DONE);
    q.service(&g, &e, EV_TFU_DONE);
    assert_eq!(q.stats.tfu_done, 2);
    assert_eq!(base_writes(&g), vec![(PA_A >> 12) as u32, (PA_B >> 12) as u32]);
    for n in 0..2 {
        let sw = nth_write(&g, mmu::MMU_PT_PA_BASE, n).unwrap();
        let start = nth_write(&g, 0x708, n).unwrap(); // TFU_ICFG
        assert!(sw < start, "switch {} before TFU start {}", n, n);
        let after: Vec<(B, u32, u32)> = g.log.borrow()[sw + 1..start].iter().filter(|w| w.0 == B::Hub).cloned().collect();
        assert!(after.iter().any(|w| w.1 == mmu::MMUC_CONTROL && w.2 & mmu::MMUC_CONTROL_FLUSH != 0), "MMUC flush");
        assert!(after.iter().any(|w| w.1 == mmu::MMU_CTL && w.2 & mmu::MMU_CTL_TLB_CLEAR != 0), "TLB clear");
    }
}

#[test]
fn no_switch_between_bin_and_render_of_one_job() {
    let (g, e, mut q) = (Gpu::new(), SwEnv::new(), q());
    let mut j = job(1, true);
    j.ctx = CtxRef { slot: 1, gen: 1, pt_pa: PA_A };
    q.push(j).unwrap();
    q.service(&g, &e, 0);
    q.service(&g, &e, INT_FLDONE);
    q.service(&g, &e, INT_FRDONE);
    assert_eq!(base_writes(&g).len(), 1);
    let sw = nth_write(&g, mmu::MMU_PT_PA_BASE, 0).unwrap();
    assert!(sw < nth_write(&g, CLE_CT0QBA, 0).unwrap());
}

#[test]
fn busy_mmu_lock_leaves_the_job_pending_until_the_next_service() {
    let (g, e, mut q) = (Gpu::new(), SwEnv::new(), q());
    q.push(cjob(1, PA_A)).unwrap();
    e.busy.set(true);
    q.service(&g, &e, 0);
    assert_eq!(q.phase(), None);
    assert!(!g.wrote(B::Core, CLE_CT1QBA));
    e.busy.set(false);
    q.service(&g, &e, 0);
    assert_eq!(q.phase(), Some(Phase::Render));
}

#[test]
fn switch_failure_does_not_start_the_job_and_resets_to_the_kernel_table() {
    let (g, e, mut q) = (Gpu::new(), SwEnv::new(), q());
    q.push(cjob(9, PA_A)).unwrap();
    e.fail.set(true);
    q.service(&g, &e, 0);
    assert!(!g.wrote(B::Core, CLE_CT0QBA) && !g.wrote(B::Core, CLE_CT1QBA) && !g.wrote(B::Core, CSD_QUEUED_CFG0),
            "the job must never start on an unknown table");
    assert!(e.inner.signalled.borrow().contains(&9), "fence signalled");
    let j = q.take_retired().unwrap();
    assert!(!j.ok, "failed, not run");
    assert_eq!(q.stats.switch_fail, 1);
    assert_eq!(q.stats.resets, 1);
    assert_eq!(e.inner.reinits.get(), 1, "reset re-programs the kernel table");
    assert_eq!(q.cur_pt(), 0);
    // The next job (switch works again) runs.
    e.fail.set(false);
    q.push(cjob(10, PA_A)).unwrap();
    q.service(&g, &e, 0);
    assert_eq!(q.phase(), Some(Phase::Render));
}

#[test]
fn reset_during_a_client_job_returns_to_the_kernel_table_then_next_job_switches() {
    let (g, e, mut q) = (Gpu::new(), SwEnv::new(), q());
    q.push(cjob(1, PA_B)).unwrap();
    q.service(&g, &e, 0);
    assert_eq!(q.cur_pt(), PA_B);
    q.reset(&g, &e);
    assert_eq!(q.cur_pt(), 0);
    q.push(cjob(2, PA_A)).unwrap();
    q.service(&g, &e, 0);
    assert_eq!(*e.switches.borrow(), vec![PA_B, PA_A]);
    assert_eq!(q.cur_pt(), PA_A);
}

// ── jobs of several clients: a job that is not ready does not hold the pipeline ─────────────────

fn of(mut j: ClJob, client: u32, keys: &[u64]) -> ClJob {
    j.ctx = CtxRef { slot: client, gen: 1, pt_pa: 0x0110_0000 + client as u64 * 0x1_0000 };
    j.keys = keys.to_vec();
    j
}
fn after(mut j: ClJob, bin: &[u64], render: &[u64]) -> ClJob {
    (j.bin_deps, j.render_deps) = (bin.to_vec(), render.to_vec());
    j
}

#[test]
fn a_waiting_job_does_not_stop_another_client() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    q.push(of(after(job(1, false), &[90], &[]), 1, &[])).unwrap();
    q.push(of(job(2, false), 1, &[])).unwrap();
    q.push(of(job(3, false), 2, &[])).unwrap();
    q.service(&g, &e, 0);
    assert_eq!(q.phase(), Some(Phase::Render));
    q.service(&g, &e, INT_FRDONE);
    assert_eq!(*e.signalled.borrow(), vec![3], "job 2 stays behind job 1 of its client");
    assert_eq!((q.phase(), q.stats.overtakes), (None, 1));
    e.done.borrow_mut().insert(90);
    q.tick(&g, &e);
    q.service(&g, &e, INT_FRDONE);
    q.service(&g, &e, INT_FRDONE);
    assert_eq!(*e.signalled.borrow(), vec![3, 1, 2]);
    assert!(q.idle());
}

#[test]
fn many_waiting_jobs_of_one_client_cost_the_others_no_time() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    let a = of(job(0, false), 1, &[]).ctx;
    let mut f = 0;
    while q.has_space_for(&a) { f += 1; q.push(of(after(job(f, false), &[1000 + f], &[]), 1, &[])).unwrap(); }
    assert_eq!(f as usize, MAX_JOBS / 2, "a share, not the whole queue");
    let t0 = e.now.get();
    let last = f + 1;
    let b = of(job(last, true), 2, &[]);
    assert!(q.has_space_for(&b.ctx));
    q.push(b).unwrap();
    q.service(&g, &e, 0);
    q.service(&g, &e, INT_FLDONE);
    q.service(&g, &e, INT_FRDONE);
    assert_eq!(*e.signalled.borrow(), vec![last]);
    assert!(e.now.get() - t0 < 100_000);
}

#[test]
fn hundreds_of_jobs_behind_a_flip_run_in_order() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    let n = MAX_JOBS as u64 / 2;
    // The first waits for a flip, every other one for its predecessor; a second client reads their buffer.
    for f in 1..n {
        let dep = if f == 1 { 9000 } else { f - 1 };
        let j = of(after(job(f, false), &[dep], &[]), 1, &[5]);
        assert!(q.has_space_for(&j.ctx));
        q.push(j).unwrap();
    }
    q.push(of(job(n, false), 2, &[5])).unwrap();
    q.service(&g, &e, 0);
    assert_eq!(q.phase(), None);
    e.done.borrow_mut().insert(9000);
    q.service(&g, &e, 0);
    for _ in 0..n { q.service(&g, &e, INT_FRDONE); }
    assert_eq!(*e.signalled.borrow(), (1..=n).collect::<Vec<u64>>());
    assert!(q.idle());
    // Finished jobs that nobody reaped keep their place, their numbers are free again.
    assert!(q.has_space());
    while q.take_retired().is_some() {}
    for f in 1..=MAX_JOBS as u64 { q.push(job(n + f, false)).unwrap(); }
    assert!(!q.has_space());
}

#[test]
fn a_shared_bo_keeps_the_order_between_clients() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    q.push(of(after(job(1, false), &[90], &[]), 1, &[3, 7])).unwrap();
    q.push(of(job(2, false), 2, &[1, 2, 7, 9])).unwrap();
    q.push(of(job(3, false), 3, &[1, 8])).unwrap(); // shares a BO with job 2 only
    q.push(of(job(4, false), 4, &[4, 5])).unwrap();
    q.service(&g, &e, 0);
    q.service(&g, &e, INT_FRDONE);
    assert_eq!((e.signalled.borrow().clone(), q.phase()), (vec![4], None));
    e.done.borrow_mut().insert(90);
    q.tick(&g, &e);
    for _ in 0..3 { q.service(&g, &e, INT_FRDONE); }
    assert_eq!(*e.signalled.borrow(), vec![4, 1, 2, 3]);
}

#[test]
fn a_waiting_render_half_makes_room_and_resumes_under_its_own_table() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    q.add_chunk(0x10_0000);
    q.push(of(after(job(1, true), &[], &[90]), 1, &[])).unwrap();
    q.service(&g, &e, 0);
    q.service(&g, &e, INT_OUTOMEM);
    q.service(&g, &e, INT_FLDONE);
    assert_eq!(q.phase(), Some(Phase::WaitRender));
    // Another job of this kind may not be set aside too; a ready one runs.
    q.push(of(after(job(2, true), &[], &[91]), 2, &[])).unwrap();
    q.service(&g, &e, 0);
    assert_eq!(q.phase(), Some(Phase::WaitRender));
    let c = of(job(3, true), 3, &[]);
    let pt = c.ctx.pt_pa;
    q.push(c).unwrap();
    q.service(&g, &e, 0);
    assert_eq!((q.phase(), q.cur_pt()), (Some(Phase::Bin), pt));
    assert_eq!(q.free_chunks(), 0, "the overflow chunk stays with job 1");
    q.service(&g, &e, INT_FLDONE);
    e.done.borrow_mut().insert(90);
    g.clear();
    q.service(&g, &e, INT_FRDONE);
    assert_eq!((q.phase(), q.cur_pt()), (Some(Phase::Render), of(job(0, true), 1, &[]).ctx.pt_pa));
    assert!(!g.wrote(B::Core, CLE_CT0QEA), "its bin half does not run twice");
    q.service(&g, &e, INT_FRDONE);
    assert_eq!(*e.signalled.borrow(), vec![3, 1]);
    assert_eq!(q.free_chunks(), 1);
}

#[test]
fn waiting_jobs_of_several_clients_time_out_together() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    for c in 1..=3u32 { q.push(of(after(job(c as u64, false), &[90], &[]), c, &[])).unwrap(); }
    // Job 4 depends on job 1, a job of this queue: no clock of its own.
    q.push(of(after(job(4, false), &[1], &[]), 4, &[])).unwrap();
    q.service(&g, &e, 0);
    e.adv(DEP_TIMEOUT_NS);
    q.tick(&g, &e);
    assert_eq!(*e.signalled.borrow(), vec![1, 2, 3]);
    assert_eq!((q.stats.dep_timeouts, q.stats.resets, q.phase()), (3, 0, Some(Phase::Render)));
}

#[test]
fn a_hang_fails_only_the_hung_job() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    q.push(of(job(1, true), 1, &[5])).unwrap();
    q.push(of(job(2, true), 1, &[])).unwrap();
    q.push(of(job(3, false), 2, &[])).unwrap();
    // These wait for the hung job: by its fence, and by the buffer it names. Its end is enough for them.
    q.push(of(after(job(4, false), &[1], &[1]), 3, &[])).unwrap();
    q.push(of(job(5, false), 4, &[5])).unwrap();
    q.service(&g, &e, 0);
    assert_eq!(q.phase(), Some(Phase::Bin));
    e.adv(HANG_TIMEOUT_NS + 1);
    q.tick(&g, &e);
    assert_eq!(*e.signalled.borrow(), vec![1]);
    assert_eq!((q.stats.timeouts, q.stats.resets, q.stats.dropped), (1, 1, 0));
    assert_eq!(q.phase(), Some(Phase::Bin), "the client's next job runs after the reset");
    q.service(&g, &e, INT_FLDONE);
    for _ in 0..4 { q.service(&g, &e, INT_FRDONE); }
    assert_eq!(*e.signalled.borrow(), vec![1, 2, 3, 4, 5]);
    assert!(q.idle());
    let mut end = vec![];
    while let Some(j) = q.take_retired() { end.push((j.fence, j.ok)); }
    assert_eq!(end, [(1, false), (2, true), (3, true), (4, true), (5, true)]);
}

#[test]
fn a_fence_that_never_comes_takes_the_queued_jobs_of_its_client_along() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    q.add_chunk(0x10_0000);
    // Its bin half has run and holds a chunk; the render half waits for ever, as do the jobs behind it.
    q.push(of(after(job(1, true), &[], &[9000]), 1, &[])).unwrap();
    q.service(&g, &e, 0);
    q.service(&g, &e, INT_OUTOMEM);
    q.service(&g, &e, INT_FLDONE);
    for f in 2..=200 { q.push(of(after(job(f, false), &[1000 + f], &[]), 1, &[5])).unwrap(); }
    q.push(of(job(201, false), 2, &[5])).unwrap();
    q.service(&g, &e, 0);
    assert_eq!(q.phase(), Some(Phase::WaitRender));
    e.adv(DEP_TIMEOUT_NS);
    q.tick(&g, &e);
    assert_eq!(*e.signalled.borrow(), (1..=200).collect::<Vec<u64>>());
    assert_eq!((q.stats.dep_timeouts, q.stats.dropped, q.stats.resets), (1, 199, 0));
    assert_eq!((q.phase(), q.free_chunks()), (Some(Phase::Render), 1), "the other client's job runs");
}

#[test]
fn a_hang_leaves_the_job_another_client_has_set_aside() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    q.add_chunk(0x10_0000);
    q.push(of(after(job(1, true), &[], &[90]), 1, &[])).unwrap();
    q.service(&g, &e, 0);
    q.service(&g, &e, INT_OUTOMEM);
    q.service(&g, &e, INT_FLDONE);
    q.push(of(job(2, false), 2, &[])).unwrap();
    q.service(&g, &e, 0);
    e.adv(HANG_TIMEOUT_NS + 1);
    q.tick(&g, &e);
    assert_eq!((e.signalled.borrow().clone(), q.free_chunks()), (vec![2], 0), "another client's job stays");
    e.adv(DEP_TIMEOUT_NS);
    q.tick(&g, &e);
    assert_eq!((e.signalled.borrow().clone(), q.free_chunks()), (vec![2, 1], 1));
    assert!(q.idle());
}

#[test]
fn the_dependency_clock_starts_with_the_submit() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    // Three clients in a row through one buffer, each waiting for a fence that never comes.
    for c in 1..=3u32 { q.push(of(after(job(c as u64, false), &[90 + c as u64], &[]), c, &[5])).unwrap(); }
    q.service(&g, &e, 0);
    e.adv(DEP_TIMEOUT_NS);
    q.tick(&g, &e);
    assert_eq!(*e.signalled.borrow(), vec![1]);
    e.adv(DEP_GRACE_NS);
    q.tick(&g, &e);
    e.adv(DEP_GRACE_NS);
    q.tick(&g, &e);
    assert_eq!(*e.signalled.borrow(), vec![1, 2, 3], "not ten seconds each");
}

#[test]
fn the_buffers_named_by_queued_jobs_are_limited() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    let many: Vec<u64> = (0..4096).collect();
    let mut f = 0;
    loop {
        let j = of(after(job(f + 1, false), &[90], &[]), 1, &many);
        if !q.has_room_for(&j) { break; }
        f += 1;
        q.push(j).unwrap();
    }
    assert_eq!(f as usize * many.len(), MAX_KEYS / 2, "a share, not the whole queue");
    assert!(q.has_room_for(&of(job(f + 1, false), 1, &[])), "a job without buffers is no burden");
    let b = of(job(f + 1, false), 2, &many);
    assert!(q.has_room_for(&b));
    q.push(b).unwrap();
    e.done.borrow_mut().insert(90);
    q.service(&g, &e, 0);
    for _ in 0..=f { q.service(&g, &e, INT_FRDONE); }
    assert_eq!(*e.signalled.borrow(), (1..=f + 1).collect::<Vec<u64>>());
    assert!(q.has_room_for(&of(job(f + 2, false), 1, &many)), "finished jobs do not count");
}

/// Busy, gap and idle add up to the wall time, and every client gets its own share.
#[test]
fn job_times_split_the_wall_time() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    let mut a = job(1, true);
    a.client = 10;
    q.push(a).unwrap();
    q.service(&g, &e, 0);
    let t0 = e.now.get();
    e.adv(2_000_000);
    q.service(&g, &e, INT_FLDONE);
    e.adv(5_000_000);
    // Queued while the first one renders: waits for it, and what follows its end is a gap, not idle time.
    let mut b = job(2, false);
    b.client = 20;
    q.push(b).unwrap();
    q.service(&g, &e, 0);
    e.adv(1_000_000);
    q.service(&g, &e, INT_FRDONE);
    e.adv(3_000_000);
    q.service(&g, &e, INT_FRDONE);
    // Nothing queued for 7 ms.
    e.adv(7_000_000);
    q.push(job(3, false)).unwrap();
    q.service(&g, &e, 0);
    let s = q.timing.sum;
    let ms = |ns: u64| (ns + 1000) / 1_000_000;
    assert_eq!((s.count[0], s.count[1]), (1, 2));
    assert_eq!((ms(s.busy_ns[0]), ms(s.busy_ns[1]), ms(s.max_ns[1])), (2, 9, 6));
    assert_eq!((ms(s.idle_ns), ms(s.gap_ns)), (7, 0));
    assert_eq!(ms(s.wait_ns), 1, "the second job waited for the end of the first");
    let share = |t: u32| s.clients.iter().find(|c| c.tgid == t && c.jobs != 0).map(|c| (c.jobs, ms(c.busy_ns)));
    assert_eq!((share(10), share(20)), (Some((1, 8)), Some((1, 3))));
    let all = s.busy_ns.iter().sum::<u64>() + s.gap_ns + s.idle_ns;
    assert!(e.now.get() - t0 - all < 100, "{all}");
    assert_eq!(q.timing.recent().map(|r| r.client).collect::<Vec<_>>(), [10, 20]);
}

/// A queued job that waits for a fence while the hardware stands still is a gap.
#[test]
fn a_wait_for_a_fence_counts_as_gap() {
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    q.push(job(1, false)).unwrap();
    q.service(&g, &e, 0);
    let mut b = job(2, false);
    b.bin_deps = vec![99];
    q.push(b).unwrap();
    q.service(&g, &e, INT_FRDONE);
    e.adv(4_000_000);
    e.done.borrow_mut().insert(99);
    q.service(&g, &e, 0);
    assert!(q.timing.sum.gap_ns >= 4_000_000 && q.timing.sum.gap_ns < 4_001_000 && q.timing.sum.idle_ns < 1000);
}

/// The ring and the client table stay bounded, and the text fits the buffer of the node.
#[test]
fn job_times_are_bounded() {
    use crate::v3d::timing::{text, CLIENTS, RING};
    let (g, e, mut q) = (Gpu::new(), Env::new(), q());
    for i in 0..300u64 {
        let mut j = job(i + 1, true);
        j.client = i as u32 % 20;
        q.push(j).unwrap();
        for bits in [0, INT_FLDONE, INT_FRDONE] { e.adv(900_000_000_000); q.service(&g, &e, bits); }
        while q.take_retired().is_some() {}
    }
    assert_eq!((q.timing.recent().count(), q.timing.sum.clients.len()), (RING, CLIENTS));
    assert!(q.timing.sum.clients.iter().any(|c| c.tgid == 19), "the last client has a place");
    let mut s = String::new();
    text(&mut s, e.now.get(), &q.timing.sum, &q.timing.recent().copied().collect::<Vec<_>>());
    assert!(s.len() < 12_000, "{}", s.len());
    assert_eq!(s.lines().filter(|l| l.starts_with("job ")).count(), RING);
}
