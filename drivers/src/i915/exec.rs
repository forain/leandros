//! G3b: user batches on the real engines — execlist submission without GuC.
//!
//! Enabled only by `i915.uapi=1 i915.exec=1` (and never on `i915.fake`).
//! `init` brings the GT up the way Linux does before the first user request
//! and records the golden context; `submit` queues a user batch; a poll
//! thread (1 ms while busy) retires requests and detects hangs.
//!
//! Bring-up (`init`): forcewake held for good, full GT reset, private PAT,
//! GT + GTT workarounds, MOCS (rcs0 + bcs0 + vcs0) and L3CC, render engine
//! workarounds and non-privileged whitelist, execlists on each engine with
//! its own status page (HWSP), then per engine one kernel request in a
//! restore-inhibited kernel context — on rcs0 the context workaround LRIs and
//! the gen9 null render state batch — whose saved image becomes the engine's
//! default state (Linux `__engines_record_defaults`). Any failure leaves
//! execution off and the UAPI answers ENODEV as in G3.
//!
//! Submission model (deliberately the simplest correct one): one request in
//! flight per engine. A request is invalidate + MI_BATCH_BUFFER_START
//! (PPGTT, non-privileged) + breadcrumb (the engine seqno into the HWSP) in
//! the (context, engine) ring; its context is submitted alone through the
//! ELSP once the engine reported active->idle for the previous one, so the
//! CPU only ever edits a context image the hardware has saved, and there is
//! no lite-restore or preemption to get wrong. The fence completes when the
//! breadcrumb lands; the next submission waits for the CSB idle event.
//!
//! Per (context, engine) an `Lrc`: the context image (copied from the default
//! state, PPHWSP cleared, registers re-initialised with this ring and the VM's
//! PML4) and the ring. To run it needs a 1 MiB GGTT slot, the image at +0 and
//! the ring at +512 KiB (`bind`). There are 1024 slots; when none is free, the
//! context that ran longest ago gives up its slot and keeps its memory, as
//! Linux evicts idle contexts from the GGTT.
//!
//! vcs0 (P3 of the hardware-decode plan) is brought up the same way —
//! execlists at 0x12000, its MOCS table, its GT interrupt bank 1 bits masked
//! and acked, media forcewake (taken with the others), GRDOM_MEDIA on a hang —
//! and checked with an in-kernel MI_STORE_DWORD self-test. Only when that
//! passes does the UAPI expose it (HAS_BSD, ENGINE_INFO class VIDEO,
//! EXEC_BSD, engine maps). Any vcs0 failure leaves vcs0 off and hidden, and
//! rcs0/bcs0 execution unaffected.
//!
//! Hangs: `HangCheck` over breadcrumb, ACTHD/HEAD and EIR. A hung request is
//! reset (RESET_CTL handshake + GDRST of the engine), the engine state is
//! re-applied (workarounds, whitelist, MOCS, execlists), its context's LRC is
//! discarded (the next submission starts from the default state again) and
//! the request completes as guilty: the UAPI counts the reset, marks the
//! context and bans it if it is not recoverable.

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::vec::Vec;
use core::sync::atomic::{fence, AtomicBool, AtomicUsize, Ordering};

use super::gt::{self, alloc_bo, alloc_pages, enable_execlists, free_bo, free_pages, map_bo, unmap_bo, Bo, KStore};
use super::hw::{self, ctx, reg, EngineClass, EngineDesc, HangCheck, HangVerdict, Ppgtt};
use super::{ctxslots, rps, wa};
use super::{delay_us, forcewake_get, forcewake_put, ilog, log, now_ns, opt, Device, Gsm, Mmio};

/// Engines driven here, in the UAPI's engine order: rcs0, bcs0, then vcs0.
pub(super) const NENG: usize = 3;
const DESCS: [&EngineDesc; NENG] = [&hw::GEN9_ENGINES[0], &hw::GEN9_ENGINES[1], &hw::GEN9_ENGINES[2]];
/// vcs0's index: its bring-up failure is not fatal, it stays off instead.
const VCS0: usize = 2;
/// Engine `e` came up (execlists, golden context, self-test).
static ENG_OK: [AtomicBool; NENG] = [const { AtomicBool::new(false) }; NENG];
/// Status-page dword the vcs0 store self-test writes (as `gt.rs`).
const HWS_TEST_INDEX: usize = 0x80;
const STORE_MAGIC: u32 = 0xC0FF_EE01;

const SLOT_SIZE: u64 = 1 << 20;
const RING_OFF: u64 = 512 << 10;
pub(super) const MAX_RING: u32 = 512 << 10;
const NSLOTS: usize = 1024;
/// Status-page dword the invalidate's post-sync write lands in.
const HWS_SCRATCH: usize = 0x34;
/// The kernel context of each engine (the golden-state recorder).
const KERNEL: Key = (0, u32::MAX, 0);

/// (`uapi::Open::gen` — unique per open for the whole boot, never the
/// recycled VFS open_id; UAPI context id; engine-map slot, 0 without a map).
///
/// The slot is part of the identity because Linux gives every entry of a
/// context's engine map its own logical context (`intel_context`, its own
/// LRC image), even when two entries name the same physical engine. iris on
/// gen9 creates exactly that: one context with the map [rcs0, rcs0], its
/// render batches on slot 0 and its compute batches on slot 1, and relies
/// on the two keeping separate hardware state. Keyed without the slot, both
/// ran in ONE image: the compute batch's PIPELINE_SELECT(GPGPU) and its own
/// STATE_BASE_ADDRESS replaced the render state iris had emitted once, and
/// every later render batch drew nothing and blitted nothing (boot 16,
/// i915gltest comp-*: the first batch rendered, everything after the first
/// glFinish — which flushes the compute batch — read back zeros).
///
/// Above the slot (8 bits) stands how often the engine map was set: new logical
/// contexts then, while the old ones may still have requests to run. A key is
/// never used again after its `release`.
pub(super) type Key = (u32, u32, u32);

/// A request that left the engine: `guilty` is set when it hung.
pub(super) struct Retired { pub eng: usize, pub seq: u64, pub guilty: Option<Key> }

/// `slot`: its place in the global GTT, if it has one.
struct Lrc { slot: Option<usize>, ctxo: Bo, ring: Bo, ring_size: u32, tail: u32, fresh: bool, pml4: u64 }

struct Req { key: Key, seq: u64, pml4: u64, ring_size: u32, pre: Vec<u32>, batch: Option<(u64, bool)> }

/// `t0`: when the context went to the ELSP (busy-time accounting).
struct Flight { req: Req, hc: HangCheck, t0: u64, done_ns: Option<u64>, idle: bool }

struct Eng {
    d: &'static EngineDesc,
    hwsp: Bo,
    csb_head: u32,
    queue: VecDeque<Req>,
    flight: Option<Flight>,
    /// The context that ran last: the engine may still hold on to its image,
    /// so it keeps its slot until another one runs.
    last: Option<Key>,
    /// The context of a request that finished without an active->idle event:
    /// its image may not be saved yet, so it stays as it is until a later
    /// request has finished.
    unsaved: Option<Key>,
    /// Until when its own next request waits for the event: starting it edits
    /// the image.
    unsaved_until: u64,
    watch: hw::IdleWatch,
    /// Requests that finished without the event, and events that came later.
    no_event: u64,
    late: u64,
    /// How many requests of a context are queued or in flight.
    pending: BTreeMap<Key, u32>,
    lrcs: BTreeMap<Key, Lrc>,
    /// Keys whose LRC is freed once nothing of theirs is queued or in flight.
    dead: BTreeSet<Key>,
    /// The golden context image (dwords), once recorded.
    default: Option<Vec<u32>>,
    /// Requests that never reached the engine, to report as retired.
    failed: Vec<Retired>,
}

struct Core {
    m: Mmio,
    g: Gsm,
    slot_base: u64,
    places: ctxslots::Places,
    evictions: u64,
    eng: Vec<Eng>,
    budget_ns: u64,
    stall_ns: u64,
    /// How long to wait for the active->idle event of a finished request.
    idle_ns: u64,
    resets: u32,
    /// GGTT address | cachelines of the rcs indirect context workaround
    /// batch every render context image points at (0: none, `i915.ctxfix=0`).
    indirect_ctx: u32,
    /// The GT frequency governor (None: `i915.rps=0`, registers untouched).
    rps: Option<hw::RpsGov>,
}

static CORE: spin::Mutex<Option<Core>> = spin::Mutex::new(None);
/// Whose the context memory is. A leaf lock, taken inside `CORE`.
static LEDGER: spin::Mutex<ctxslots::Ledger> = spin::Mutex::new(ctxslots::Ledger::new());

fn clamp_ring(size: u32) -> u32 { size.clamp(16 << 10, MAX_RING).next_power_of_two() }

/// Context `key` of user `uid` is about to run on engine `eng`: its image and
/// ring are made here. ENOMEM when there is no memory for them, or its open or
/// its user has as much context memory as they may have. Asked before the
/// request gets its seqno.
pub(super) fn admit(eng: usize, key: Key, uid: u32, ring_size: u32) -> Result<(), i32> {
    let ring = clamp_ring(ring_size);
    let kib = [hw::context_size(DESCS[eng].class) as u64, ring as u64].iter().map(|&s| 4usize << gt::order_for(s)).sum();
    let total = ctxslots::total(crate::kenv::mm::buddy::total_pages() * 4);
    // The image is one block of 128 KiB below 4 GiB. Page-cache pages there
    // are given back in growing numbers until it is found: 1, 8 and 64 MiB.
    let mut reclaim = [256usize, 2048, 16384].into_iter();
    loop {
        {
            let mut g = CORE.lock();
            if !LEDGER.lock().admit(eng, key, uid, kib, total) { return Err(12); }
            let Some(c) = g.as_mut() else { return Ok(()) };
            if c.lrc(eng, key, ring, 0).is_ok() { return Ok(()); }
            if !c.busy(eng, key) { LEDGER.lock().put(eng, key); }
        }
        // Not under CORE, so the engines go on while this takes its time. The caller holds STATE: other submits wait.
        let Some(want) = reclaim.next() else { return Err(12) };
        if crate::kenv::mm::pagecache::reclaim_below(want, gt::LOW4G) == 0 { return Err(12); }
    }
}
static READY: AtomicBool = AtomicBool::new(false);
/// Kernel VA of each engine's status-page seqno dword (0: not ready), for
/// the lock-free completion check `hw_done`.
static HW_SEQ_VA: [AtomicUsize; NENG] = [const { AtomicUsize::new(0) }; NENG];

/// Lock-free: has engine `e`'s breadcrumb for `seq` landed? The breadcrumb
/// is written after the request's flushes (RT/depth/DC flush + CS stall on
/// rcs, MI_FLUSH_DW on bcs), so the request's writes are visible once it
/// shows. Lets a fence waiter see completion without waiting for the poll
/// thread to retire it (the poll thread still does the bookkeeping: CSB,
/// next request, hang detection).
pub(super) fn hw_done(e: usize, seq: u64) -> bool {
    let Some(a) = HW_SEQ_VA.get(e) else { return false };
    let va = a.load(Ordering::Acquire);
    if va == 0 { return false; }
    let hw = unsafe { core::ptr::read_volatile(va as *const u32) };
    hw.wrapping_sub(seq as u32) as i32 >= 0
}

pub(super) fn ready() -> bool { READY.load(Ordering::Acquire) }

/// MMIO VA of the real GT once exec is up (0: never brought up), for the
/// lock-free kexec quiesce.
static KEXEC_MMIO: AtomicUsize = AtomicUsize::new(0);

/// kexec quiesce: no new submissions, every engine's ring stopped
/// (MI_MODE.STOP_RING, waited for MODE_IDLE, 1 ms each), then a full GT
/// reset (GDRST GRDOM_FULL), which leaves the display engine (and the
/// scanout the next kernel's console reuses) alone. Forcewake is held from
/// bring-up on. Lock-free; busy-waits only. `None` if exec never ran.
pub(super) fn kexec_quiesce() -> Option<alloc::string::String> {
    let va = KEXEC_MMIO.load(Ordering::Acquire);
    if va == 0 { return None; }
    READY.store(false, Ordering::Release);
    let m = Mmio { va };
    let mut idle = 0;
    for e in hw::GEN9_ENGINES.iter() {
        m.w(e.mmio_base + reg::RING_MI_MODE, hw::masked_en(reg::STOP_RING));
        if m.wait(e.mmio_base + reg::RING_MI_MODE, reg::MODE_IDLE, reg::MODE_IDLE, 1000).is_ok() { idle += 1; }
    }
    gt::full_gt_reset(&m);
    Some(alloc::format!("i915: rings stopped ({}/{} idle), GT reset (GRDOM_FULL); display left as is",
        idle, hw::GEN9_ENGINES.len()))
}

/// Did engine `e` come up? (vcs0 may stay off while rcs0/bcs0 run.)
pub(super) fn engine_ok(e: usize) -> bool { ENG_OK.get(e).map_or(false, |a| a.load(Ordering::Acquire)) }

impl Core {
    fn r(&self, e: usize, off: u32) -> u32 { self.m.r(self.eng[e].d.mmio_base + off) }

    /// Has `key` a request queued or in flight on engine `e`?
    fn busy(&self, e: usize, key: Key) -> bool { self.eng[e].pending.contains_key(&key) }

    fn queue(&mut self, e: usize, req: Req) {
        *self.eng[e].pending.entry(req.key).or_insert(0) += 1;
        self.eng[e].queue.push_back(req);
    }

    /// A request of `key` has left the queue and the engine.
    fn left(&mut self, e: usize, key: Key) {
        let p = &mut self.eng[e].pending;
        match p.get_mut(&key) { Some(n) if *n > 1 => *n -= 1, _ => { p.remove(&key); } }
        self.reap(e, key);
    }

    /// The engine has saved every image but that of `now`, if any.
    fn set_unsaved(&mut self, e: usize, now: Option<Key>) {
        let old = core::mem::replace(&mut self.eng[e].unsaved, now);
        if let Some(k) = old { self.reap(e, k); }
    }

    /// Give the LRC of `key` a slot, if it has none. The other contexts' slots
    /// are taken only from those the engines are done with: not in flight, and
    /// not the last one that ran. One request runs per engine, so with
    /// `unsaved` and the kernel contexts at most `4 * NENG` slots are kept.
    fn bind(&mut self, e: usize, key: Key) -> Result<(), &'static str> {
        if let Some(s) = self.eng[e].lrcs.get(&key).and_then(|l| l.slot) { self.places.touch(s); return Ok(()); }
        let eng = &self.eng;
        let in_use = |(e, k): (usize, Key)| k == KERNEL || eng[e].last == Some(k) || eng[e].unsaved == Some(k) || eng[e].flight.as_ref().map_or(false, |f| f.req.key == k);
        let (slot, out) = self.places.take((e, key), in_use).ok_or("out of GGTT context slots")?;
        if let Some(o) = out.and_then(|(oe, ok)| self.eng[oe].lrcs.get_mut(&ok)) {
            unmap_bo(&mut o.ctxo, &self.g);
            unmap_bo(&mut o.ring, &self.g);
            o.slot = None;
            self.evictions += 1;
            if self.evictions.is_power_of_two() { ilog!("exec: {} idle contexts gave up their GGTT slot", self.evictions); }
        }
        let base = self.slot_base + slot as u64 * SLOT_SIZE;
        let l = self.eng[e].lrcs.get_mut(&key).expect("lrc");
        map_bo(&mut l.ctxo, base, &self.g);
        map_bo(&mut l.ring, base + RING_OFF, &self.g);
        l.ctxo.wr(ctx::LRC_STATE_PN * 1024 + ctx::RING_START, l.ring.ggtt as u32);
        l.slot = Some(slot);
        // The engine may remember another context at this address.
        l.fresh = true;
        fence(Ordering::SeqCst);
        self.m.w(reg::GFX_FLSH_CNTL_GEN6, 1);
        Ok(())
    }

    /// Engine registers Linux re-applies after any reset of the engine.
    fn engine_regs(&self, e: usize) {
        let m = &self.m;
        let d = self.eng[e].d;
        if d.class == EngineClass::Render {
            for w in wa::gen9_rcs_engine_was().0 {
                let old = if w.needs_read() { m.r(w.reg) } else { 0 };
                m.w(w.reg, w.value(old));
            }
            for (r, v) in wa::whitelist_writes(d.mmio_base, &wa::KBL_RCS_WHITELIST) { m.w(r, v); }
            for (r, v) in wa::mocs_writes(wa::r::GEN9_RCS0_MOCS0) { m.w(r, v); }
            for (r, v) in wa::l3cc_writes() { m.w(r, v); }
        } else {
            // init_mocs_table (Linux intel_mocs.c): each engine's own table,
            // GEN9_BCS0_MOCS(0) = 0xCC00, GEN9_MFX0_MOCS(0) = 0xC900.
            let mocs0 = if d.class == EngineClass::VideoDecode { wa::r::GEN9_VCS0_MOCS0 } else { wa::r::GEN9_BCS0_MOCS0 };
            for (r, v) in wa::mocs_writes(mocs0) { m.w(r, v); }
        }
        // The engine's GT interrupt bits (gen8_gt_irq_reset/postinstall,
        // Linux gen8_engine_irq / intel_gt_irq.c): rcs0/bcs0 in bank 0,
        // vcs0 in bank 1 at GEN8_VCS0_IRQ_SHIFT. Completion is polled here,
        // so the bits stay masked; stale IIR bits are acked (twice: the IIR
        // is double-buffered) so `vblank::isr` never sees them.
        let (bank, shift) = (d.irq.0 as u32, d.irq.1 as u32);
        let base = reg::GEN8_GT_ISR0 + 0x10 * bank;
        let bits = 0xFFFFu32 << shift;
        m.w(base + reg::GEN8_GT_IMR_OFF, m.r(base + reg::GEN8_GT_IMR_OFF) | bits);
        m.w(base + reg::GEN8_GT_IIR_OFF, bits);
        m.w(base + reg::GEN8_GT_IIR_OFF, bits);
    }

    /// The LRC of `key` on engine `e`, created on first use.
    fn lrc(&mut self, e: usize, key: Key, ring_size: u32, pml4: u64) -> Result<(), &'static str> {
        // A released context's LRC is still used here by the requests it
        // queued BEFORE it was released (a process exiting or killed with
        // batches queued): `reap` keeps the LRC until they drained.
        if self.eng[e].lrcs.contains_key(&key) { return Ok(()); }
        let class = self.eng[e].d.class;
        let csize = hw::context_size(class) as u64;
        let ctxo = alloc_pages(csize).ok_or("out of memory (context image)")?;
        let Some(ring) = alloc_pages(ring_size as u64) else { free_pages(&ctxo); return Err("out of memory (ring)") };
        let inhibit = match &self.eng[e].default {
            Some(img) => {
                for (i, &v) in img.iter().enumerate() { ctxo.wr(i, v); }
                // Linux clears the per-process HWSP page of the copy.
                for i in 0..1024 { ctxo.wr(i, 0); }
                false
            }
            None => true,
        };
        let mut regs = alloc::vec![0u32; 1024];
        if !inhibit { for (i, r) in regs.iter_mut().enumerate() { *r = ctxo.rd(ctx::LRC_STATE_PN * 1024 + i); } }
        hw::lrc_init_regs(&mut regs, &hw::LrcInit {
            class, mmio_base: self.eng[e].d.mmio_base, ring_ggtt: 0 /* `bind` */, ring_size,
            head: 0, tail: 0, pml4, inhibit, rpcs: 0, indirect_ctx: self.indirect_ctx,
        });
        for (i, &v) in regs.iter().enumerate() { ctxo.wr(ctx::LRC_STATE_PN * 1024 + i, v); }
        self.eng[e].lrcs.insert(key, Lrc { slot: None, ctxo, ring, ring_size, tail: 0, fresh: true, pml4 });
        Ok(())
    }

    fn free_lrc(&mut self, e: usize, key: Key) {
        if let Some(l) = self.eng[e].lrcs.remove(&key) {
            let Some(slot) = l.slot else { free_pages(&l.ctxo); free_pages(&l.ring); return };
            free_bo(&l.ctxo, &self.g);
            free_bo(&l.ring, &self.g);
            self.places.free(slot);
            self.m.w(reg::GFX_FLSH_CNTL_GEN6, 1);
        }
    }

    /// Free the LRC of `key` if it was released and is no longer in use.
    fn reap(&mut self, e: usize, key: Key) {
        if self.busy(e, key) || self.eng[e].unsaved == Some(key) || !self.eng[e].dead.remove(&key) { return; }
        self.free_lrc(e, key);
        LEDGER.lock().put(e, key);
    }

    /// Start the next queued request if the engine is free. A request whose
    /// context cannot be set up completes at once as guilty (`failed`).
    fn pump(&mut self, e: usize) {
        while self.eng[e].flight.is_none() {
            let eng = &mut self.eng[e];
            let Some(next) = eng.queue.front().map(|r| r.key) else { return };
            if eng.unsaved == Some(next) && now_ns() < eng.unsaved_until { return; }
            let Some(req) = eng.queue.pop_front() else { return };
            if let Err(why) = self.lrc(e, req.key, req.ring_size, req.pml4).and_then(|_| self.bind(e, req.key)) {
                ilog!("{}: request {} of context {:?} dropped: {}", self.eng[e].d.name, req.seq, req.key, why);
                if req.key != KERNEL { self.eng[e].failed.push(Retired { eng: e, seq: req.seq, guilty: Some(req.key) }); }
                self.left(e, req.key);
                continue;
            }
            self.start(e, req);
        }
    }

    fn start(&mut self, e: usize, req: Req) {
        // What comes from now on is not older than this request.
        self.drain_csb(e);
        let d = self.eng[e].d;
        let hwsp = self.eng[e].hwsp;
        let scratch = (hwsp.ggtt + HWS_SCRATCH as u64 * 4) as u32;
        let seq_addr = (hwsp.ggtt + hw::HWS_SEQNO_INDEX as u64 * 4) as u32;
        let cs = hw::build_request(d.class, scratch, seq_addr, req.seq as u32, &req.pre, req.batch);
        let l = self.eng[e].lrcs.get_mut(&req.key).expect("lrc");
        let bytes = cs.len() as u32 * 4;
        let (noops, start) = hw::ring_place(l.tail, bytes, l.ring_size).expect("request larger than its ring");
        for i in 0..noops { l.ring.wr((l.tail / 4 + i) as usize, hw::cmd::MI_NOOP); }
        for (i, &v) in cs.iter().enumerate() { l.ring.wr((start / 4) as usize + i, v); }
        l.tail = (start + bytes) % l.ring_size;
        let rd = |i: usize| ctx::LRC_STATE_PN * 1024 + i;
        l.ctxo.wr(rd(ctx::RING_TAIL), l.tail);
        if l.pml4 != req.pml4 {
            l.ctxo.wr(rd(ctx::PDP0_UDW), (req.pml4 >> 32) as u32);
            l.ctxo.wr(rd(ctx::PDP0_LDW), req.pml4 as u32);
            l.pml4 = req.pml4;
        }
        let (lrca, fresh) = (l.ctxo.ggtt as u32, l.fresh);
        l.fresh = false;
        let desc = hw::ctx_descriptor(lrca, self.eng[e].watch.start(), true, fresh);
        self.eng[e].last = Some(req.key);
        fence(Ordering::SeqCst);
        for w in hw::elsp_writes(desc, 0) { self.m.w(d.mmio_base + reg::RING_ELSP, w); }
        let now = now_ns();
        self.eng[e].flight = Some(Flight { req, hc: HangCheck::new(now, self.budget_ns, self.stall_ns), t0: now, done_ns: None, idle: false });
    }

    /// Read the CSB events since the last call; true if the engine has saved
    /// the running context. The late event of an earlier one ends its hold.
    fn drain_csb(&mut self, e: usize) -> bool {
        let eng = &mut self.eng[e];
        let wr = eng.hwsp.rd(hw::HWS_CSB_WRITE_INDEX) & 7;
        if wr >= hw::CSB_ENTRIES || wr == eng.csb_head { return false; }
        fence(Ordering::Acquire);
        let (mut idle, mut earlier) = (false, false);
        for i in hw::csb_pending(eng.csb_head, wr) {
            let at = hw::HWS_CSB_BUF0_INDEX + 2 * i as usize;
            match eng.watch.event(eng.hwsp.rd(at), eng.hwsp.rd(at + 1)) {
                hw::Idle::Running => idle = true,
                hw::Idle::Earlier => earlier = true,
                hw::Idle::No => {}
            }
        }
        eng.csb_head = wr;
        self.m.w(eng.d.mmio_base + reg::RING_CONTEXT_STATUS_PTR, (0x700 << 16) | (wr << 8));
        if earlier {
            eng.late += 1;
            if eng.late.is_power_of_two() { ilog!("{}: {} active->idle events came late", eng.d.name, eng.late); }
            self.set_unsaved(e, None);
        }
        idle
    }

    /// Advance engine `e`: retire, detect hangs, start the next request.
    fn poll(&mut self, e: usize, out: &mut Vec<Retired>) {
        out.append(&mut self.eng[e].failed);
        if self.eng[e].flight.is_none() {
            if self.eng[e].unsaved.is_some() { self.drain_csb(e); }
            self.pump(e);
            return;
        }
        let idle = self.drain_csb(e);
        let now = now_ns();
        let hw_seq = self.eng[e].hwsp.rd(hw::HWS_SEQNO_INDEX);
        let (acthd, head, eir) = (
            (self.r(e, reg::RING_ACTHD_UDW) as u64) << 32 | self.r(e, reg::RING_ACTHD) as u64,
            self.r(e, reg::RING_HEAD), self.r(e, reg::RING_EIR));
        let name = self.eng[e].d.name;
        let f = self.eng[e].flight.as_mut().expect("flight");
        f.idle |= idle;
        if f.done_ns.is_none() {
            let done = hw_seq.wrapping_sub(f.req.seq as u32) as i32 >= 0;
            match f.hc.sample(now, done, acthd, head, eir) {
                HangVerdict::Done => {
                    f.done_ns = Some(now);
                    if f.req.key != KERNEL {
                        out.push(Retired { eng: e, seq: f.req.seq, guilty: None });
                        if let Some(b) = rps::BUSY_NS.get(e) { b.fetch_add(now.wrapping_sub(f.t0), Ordering::Relaxed); }
                    }
                }
                HangVerdict::Running => {}
                v => {
                    ilog!("{}: request {} of context {:?} {} (HEAD=0x{:x} ACTHD=0x{:x} EIR=0x{:x} seqno(hwsp)={})", name, f.req.seq,
                        f.req.key, if v == HangVerdict::Hung { "HUNG" } else { "TIMED OUT" }, head, acthd, eir, hw_seq);
                    let key = f.req.key;
                    let seq = f.req.seq;
                    self.fail_flight(e, true);
                    if key != KERNEL { out.push(Retired { eng: e, seq, guilty: Some(key) }); }
                    self.pump(e);
                    return;
                }
            }
        }
        let (st_hi, st_lo, csb_ptr) = (self.r(e, reg::RING_EXECLIST_STATUS_HI), self.r(e, reg::RING_EXECLIST_STATUS_LO),
                                       self.r(e, reg::RING_CONTEXT_STATUS_PTR));
        let f = self.eng[e].flight.as_mut().expect("flight");
        let Some(t) = f.done_ns else { return };
        let saved = f.idle;
        if saved || now.wrapping_sub(t) >= self.idle_ns {
            let (key, seq) = (f.req.key, f.req.seq);
            if !saved {
                // The breadcrumb landed a while ago but no active->idle event
                // arrived: go on, the request is complete.
                self.eng[e].no_event += 1;
                let n = self.eng[e].no_event;
                if n.is_power_of_two() {
                    ilog!("{}: no active->idle CSB event {} ms after request {} (EXECLIST_STATUS=0x{:08x}_{:08x} CSB_PTR=0x{:08x}; {} so far); continuing",
                        name, self.idle_ns / 1_000_000, seq, st_hi, st_lo, csb_ptr, n);
                }
            }
            self.eng[e].flight = None;
            self.eng[e].watch.end(saved);
            self.eng[e].unsaved_until = t + self.idle_ns.max(100_000_000);
            self.set_unsaved(e, if saved { None } else { Some(key) });
            self.left(e, key);
            self.pump(e);
        }
    }

    /// Take the in-flight request off the engine: reset it if it is
    /// running, and discard its context's LRC.
    fn fail_flight(&mut self, e: usize, reset: bool) {
        let Some(f) = self.eng[e].flight.take() else { return };
        if reset {
            gt::reset_engine(&self.m, self.eng[e].d);
            self.resets += 1;
            self.engine_regs(e);
            let hwsp = self.eng[e].hwsp;
            let (_, head) = enable_execlists(&self.m, self.eng[e].d, &hwsp);
            self.eng[e].csb_head = head;
            // The hung breadcrumb never landed; later ones carry larger seqnos.
        }
        if f.req.key != KERNEL { self.free_lrc(e, f.req.key); }
        self.eng[e].watch.reset();
        self.set_unsaved(e, None);
        self.left(e, f.req.key);
    }
}

/// Queue a user batch on engine `eng` for context `key` whose VM's PML4 is
/// `pml4`; `seq` is the engine seqno the UAPI assigned (strictly increasing
/// per engine, submitted in order).
pub(super) fn submit(eng: usize, key: Key, seq: u64, batch: u64, pml4: u64, ring_size: u32) -> Result<(), i32> {
    let mut g = CORE.lock();
    let c = g.as_mut().ok_or(19)?;
    if !engine_ok(eng) { return Err(19); }
    let ring_size = clamp_ring(ring_size);
    c.queue(eng, Req { key, seq, pml4, ring_size, pre: Vec::new(), batch: Some((batch, true)) });
    if let Some(s) = rps::SUBMITS.get(eng) { s.fetch_add(1, Ordering::Relaxed); }
    // First submit after idle: ask for RP0 before the batch starts.
    if let Some(g) = c.rps.as_mut() {
        if let Some(f) = g.on_submit(now_ns()) { rps::write_req(&c.m, g, f); }
    }
    c.pump(eng);
    Ok(())
}

/// Context `ctx` of the open `gen` is gone, or (None) all of them: free their
/// LRCs once their requests are done. A part at a time, so that the other
/// clients and the poll thread get the lock in between.
pub(super) fn release(gen: u32, ctx: Option<u32>) {
    crate::kenv::sched::ksync::must_finish_begin();
    for e in 0..NENG {
        // Every context that was admitted, also one whose first request still
        // waits.
        let keys = LEDGER.lock().select(e, gen, ctx);
        for part in keys.chunks(32) {
            let mut g = CORE.lock();
            for &k in part {
                match g.as_mut() {
                    Some(c) => { c.eng[e].dead.insert(k); c.reap(e, k); }
                    // Soft engine: nothing is queued or in flight.
                    None => LEDGER.lock().put(e, k),
                }
            }
        }
    }
    crate::kenv::sched::ksync::must_finish_end();
}

fn poll_all(out: &mut Vec<Retired>) -> bool {
    let mut g = CORE.lock();
    let Some(c) = g.as_mut() else { return false };
    for e in 0..NENG { c.poll(e, out); }
    let busy = c.eng.iter().any(|e| e.flight.is_some() || !e.queue.is_empty());
    if busy { rps::sample_busy(); }
    if let Some(g) = c.rps.as_mut() {
        if let Some(f) = g.on_poll(now_ns(), busy) { rps::write_req(&c.m, g, f); }
    }
    busy
}

/// The poll period while work is queued or in flight (`i915.poll_us`).
static POLL_BUSY_NS: AtomicUsize = AtomicUsize::new(200_000);

fn poll_thread(retire: fn(&[Retired])) {
    POLL_BUSY_NS.store(opt("i915.poll_us").unwrap_or(200).clamp(20, 5_000) as usize * 1000, Ordering::Relaxed);
    let mut out = Vec::new();
    loop {
        out.clear();
        let busy = poll_all(&mut out);
        if !out.is_empty() { retire(&out); }
        rps::stat_tick();
        // Busy: 200 us (one-shot timer), not msleep(1), which can sleep a
        // whole tick and left a ~5 ms bubble between requests on one engine.
        if busy { crate::kenv::sched::kthread::sleep_ns(POLL_BUSY_NS.load(Ordering::Relaxed) as u64) } else { crate::kenv::sched::kthread::msleep(5) }
    }
}

// ── bring-up ─────────────────────────────────────────────────────────────────

/// Run one kernel request synchronously (bring-up only).
fn run_kernel(c: &mut Core, e: usize, pre: Vec<u32>, batch: Option<(u64, bool)>, pml4: u64, ms: u64) -> bool {
    let hwsp = c.eng[e].hwsp;
    hwsp.wr(hw::HWS_SEQNO_INDEX, 0);
    c.queue(e, Req { key: KERNEL, seq: 1, pml4, ring_size: 16 << 10, pre, batch });
    c.pump(e);
    let t0 = now_ns();
    let mut sink = Vec::new();
    while c.eng[e].flight.is_some() || !c.eng[e].queue.is_empty() {
        c.poll(e, &mut sink);
        if now_ns().wrapping_sub(t0) > ms * 1_000_000 * 2 { break; }
        delay_us(100);
    }
    let ok = c.eng[e].flight.is_none() && hwsp.rd(hw::HWS_SEQNO_INDEX) == 1;
    if c.eng[e].flight.is_some() { c.fail_flight(e, true); }
    hwsp.wr(hw::HWS_SEQNO_INDEX, 0);
    ok
}

/// The `gt.rs` store self-test on engine `e`, as a kernel request: an
/// MI_STORE_DWORD_IMM (GGTT) of a magic into the status page, checked by
/// the CPU. Same log line as `gt::store_test`.
fn store_selftest(c: &mut Core, e: usize, pml4: u64, budget: u64) -> bool {
    let hwsp = c.eng[e].hwsp;
    hwsp.wr(HWS_TEST_INDEX, 0);
    fence(Ordering::SeqCst);
    let mut pre = Vec::new();
    hw::cmd::store_dword_ggtt(&mut pre, hwsp.ggtt + HWS_TEST_INDEX as u64 * 4, STORE_MAGIC);
    let name = alloc::format!("store/{}", DESCS[e].name);
    let t = now_ns();
    let done = run_kernel(c, e, pre, None, pml4, budget);
    let us = now_ns().wrapping_sub(t) / 1000;
    if !done {
        ilog!("self-test {}: request did not complete after {} us; {} stays off (rcs0/bcs0 unaffected)", name, us, DESCS[e].name);
        return false;
    }
    ilog!("self-test {}: request 1 completed in {} us", name, us);
    let got = hwsp.rd(HWS_TEST_INDEX);
    ilog!("self-test {}: status page dword 0x{:x} = 0x{:08x} (want 0x{:08x}) {}", name, HWS_TEST_INDEX, got, STORE_MAGIC,
        if got == STORE_MAGIC { "PASS" } else { "FAIL" });
    got == STORE_MAGIC
}

/// Bring the GT up for user execution and record the golden contexts.
/// `retire` is called from the poll thread with completed requests.
pub(super) fn init(d: &Device, sseu: &hw::Sseu, retire: fn(&[Retired])) -> bool {
    let t0 = now_ns();
    let g = match d.gsm { Some(g) => g, None => { log("exec: no GGTT mapping"); return false; } };
    if d.gmch.ggtt_size < 2 << 30 { log("exec: GGTT smaller than 2 GiB; not supported"); return false; }
    let m = d.mmio;
    let rev = if d.fake { 7 } else { d.func.read8(0x08) };
    let step = wa::kbl_step(rev);
    ilog!("=== G3b exec bring-up: KBL rev {:02x} (step ordinal {}) ===", rev, step);
    if !d.fake && d.func.command() & crate::kenv::pci::CMD_BUS_MASTER == 0 { d.func.set_bus_master(true); }
    if let Err(dom) = forcewake_get(&m) { ilog!("exec: forcewake domain '{}' did not ack", dom); return false; }
    if opt("i915.reset") != Some(0) { gt::full_gt_reset(&m); }
    let pat = hw::gen9_private_ppat();
    m.w(reg::GEN8_PRIVATE_PAT_LO, pat as u32);
    m.w(reg::GEN8_PRIVATE_PAT_HI, (pat >> 32) as u32);
    // GT workarounds (steer MCR to the first enabled slice/subslice).
    let (sl, ss) = (sseu.slice_mask.trailing_zeros(), sseu.subslice_mask.trailing_zeros());
    let gtw = wa::kbl_gt_was(step, sl, ss);
    let mut lost = 0;
    for w in &gtw.0 {
        let old = if w.needs_read() { m.r(w.reg) } else { 0 };
        m.w(w.reg, w.value(old));
        if !w.holds(m.r(w.reg)) { lost += 1; }
    }
    for &(r, v) in wa::GTT_WAS.iter() { m.w(r, v); }
    ilog!("PAT 0x{:016x}, {} GT workarounds ({} did not read back), MOCS/L3CC + rcs0 workarounds/whitelist next", pat, gtw.0.len(), lost);

    let slot_base = (d.gmch.ggtt_size - (16 << 20) - NSLOTS as u64 * SLOT_SIZE) & !(SLOT_SIZE - 1);
    let mut c = Core {
        m, g, slot_base, places: ctxslots::Places::new(NSLOTS), evictions: 0, eng: Vec::new(),
        budget_ns: opt("i915.batch_ms").unwrap_or(20_000).clamp(100, 600_000) * 1_000_000,
        stall_ns: opt("i915.hang_ms").unwrap_or(3_000).clamp(50, 60_000) * 1_000_000,
        // `i915.idle_ms=0` (testing): no wait, so that most events come late.
        idle_ns: opt("i915.idle_ms").unwrap_or(100).min(10_000) * 1_000_000,
        resets: 0, indirect_ctx: 0, rps: None,
    };
    // Slots 0..NENG hold the engines' status pages (one page each).
    for (i, desc) in DESCS.iter().enumerate() {
        c.places.fix();
        let hwsp = match alloc_bo(4096, slot_base + i as u64 * SLOT_SIZE, &g) {
            Some(b) => b,
            None => { log("exec: out of memory"); forcewake_put(&m); return false; }
        };
        c.eng.push(Eng { d: desc, hwsp, csb_head: hw::CSB_ENTRIES - 1, queue: VecDeque::new(), flight: None, last: None, unsaved: None, unsaved_until: 0, watch: Default::default(), no_event: 0, late: 0,
                         pending: BTreeMap::new(), lrcs: BTreeMap::new(), dead: BTreeSet::new(), default: None, failed: Vec::new() });
    }
    m.w(reg::GFX_FLSH_CNTL_GEN6, 1);
    for e in 0..NENG {
        c.engine_regs(e);
        let hwsp = c.eng[e].hwsp;
        let (ok, head) = enable_execlists(&m, DESCS[e], &hwsp);
        c.eng[e].csb_head = head;
        if !ok && e == VCS0 { ilog!("exec: {}: run-list enable did not stick; {} stays off", DESCS[e].name, DESCS[e].name); continue; }
        if !ok { ilog!("exec: {}: run-list enable did not stick", DESCS[e].name); forcewake_put(&m); return false; }
        ENG_OK[e].store(true, Ordering::Release);
    }
    // An empty VM (every address leads to the scratch page) for the kernel
    // contexts: their batches run from the GGTT.
    let kpt = match Ppgtt::new(&mut KStore) { Ok(p) => p, Err(_) => { log("exec: out of memory"); forcewake_put(&m); return false; } };
    // The null render state batch, in its own slot.
    let rs_slot = c.places.fix().expect("slot");
    let rs_ggtt = slot_base + rs_slot as u64 * SLOT_SIZE;
    let (rs, rs_len) = wa::renderstate_batch(rs_ggtt).expect("renderstate relocations");
    let rs_bo = match alloc_bo(rs.len() as u64 * 4, rs_ggtt, &g) { Some(b) => b, None => { forcewake_put(&m); return false; } };
    for (i, &v) in rs.iter().enumerate() { rs_bo.wr(i, v); }
    // The gen9 indirect context workaround batch (Linux `lrc_init_wa_ctx`),
    // 64 KiB into the render state slot, its scratch one page further.
    // `i915.ctxfix=0`: no batch, images as before lane gpuctx.
    if opt("i915.ctxfix") != Some(0) {
        let bb_ggtt = rs_ggtt + 0x10000;
        let wa_bb = wa::gen9_indirect_ctx_bb((bb_ggtt + 4096) as u32);
        match alloc_bo(8192, bb_ggtt, &g) {
            Some(b) => {
                for (i, &v) in wa_bb.iter().enumerate() { b.wr(i, v); }
                c.indirect_ctx = bb_ggtt as u32 | (wa_bb.len() as u32 * 4 / 64);
                ilog!("rcs0: indirect context workaround batch, {} dwords at GGTT 0x{:x} (i915.ctxfix=0 disables)", wa_bb.len(), bb_ggtt);
            }
            None => log("exec: no memory for the indirect context workaround batch; continuing without"),
        }
    }
    fence(Ordering::SeqCst);
    m.w(reg::GFX_FLSH_CNTL_GEN6, 1);
    let ctx_was = wa::kbl_ctx_was(step);
    let budget = opt("i915.timeout_ms").unwrap_or(500).clamp(10, 10_000);
    for e in 0..NENG {
        if !ENG_OK[e].load(Ordering::Acquire) { continue; }
        let (pre, batch) = if DESCS[e].class == EngineClass::Render {
            let mut pre = Vec::new();
            let scratch = (c.eng[e].hwsp.ggtt + HWS_SCRATCH as u64 * 4) as u32;
            hw::cmd::rcs_barrier(&mut pre, scratch);
            pre.extend(wa::ctx_wa_lri(&ctx_was));
            (pre, Some((rs_ggtt, false)))
        } else {
            (Vec::new(), None)
        };
        let t = now_ns();
        if !run_kernel(&mut c, e, pre, batch, kpt.pml4, budget) {
            if e == VCS0 {
                ilog!("exec: {}: the golden-context request did not complete; {} stays off (rcs0/bcs0 unaffected)", DESCS[e].name, DESCS[e].name);
                ENG_OK[e].store(false, Ordering::Release);
                continue;
            }
            ilog!("exec: {}: the golden-context request did not complete; hardware execution stays off", DESCS[e].name);
            forcewake_put(&m);
            return false;
        }
        let l = c.eng[e].lrcs.get(&KERNEL).expect("kernel lrc");
        let n = hw::context_size(DESCS[e].class) / 4;
        let img: Vec<u32> = (0..n).map(|i| l.ctxo.rd(i)).collect();
        let rd = |i: usize| img[ctx::LRC_STATE_PN * 1024 + i];
        ilog!("{}: golden context recorded in {} us ({}{} dwords; saved RING_HEAD=0x{:x} TAIL=0x{:x} CTX_CONTROL=0x{:08x})",
            DESCS[e].name, now_ns().wrapping_sub(t) / 1000,
            if batch.is_some() { alloc::format!("{} ctx workarounds + null state {} bytes, ", ctx_was.0.len(), rs_len) } else { alloc::string::String::new() },
            n, rd(ctx::RING_HEAD), rd(ctx::RING_TAIL), rd(ctx::CONTEXT_CONTROL));
        c.eng[e].default = Some(img);
        if e == VCS0 && !store_selftest(&mut c, e, kpt.pml4, budget) { ENG_OK[e].store(false, Ordering::Release); }
    }
    for e in 0..NENG { HW_SEQ_VA[e].store(c.eng[e].hwsp.va + hw::HWS_SEQNO_INDEX * 4, Ordering::Release); }
    // GT frequency: software RPS (forcewake is held from here on). Only on
    // the real part: the fake device never gets this far.
    if !d.fake { c.rps = rps::enable(&m); }
    if !d.fake { KEXEC_MMIO.store(m.va, Ordering::Release); }
    *CORE.lock() = Some(c);
    // Kernel VM, render state and kernel contexts stay allocated (about 200 KiB).
    core::mem::forget(kpt);
    READY.store(true, Ordering::Release);
    if crate::kenv::sched::kthread::spawn("i915-exec", move || poll_thread(retire)).is_none() {
        READY.store(false, Ordering::Release);
        log("exec: could not start the poll thread; hardware execution stays off");
        return false;
    }
    ilog!("=== G3b exec ready in {} ms: rcs0 + bcs0{}, execlists, golden contexts recorded, forcewake held ===",
        now_ns().wrapping_sub(t0) / 1_000_000,
        if engine_ok(VCS0) { " + vcs0" } else { " (vcs0 off)" });
    true
}
