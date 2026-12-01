//! `rpi-hevc-dec`: the Pi 5 HEVC decoder as a Linux-style STATEFUL V4L2 decoder.
//!
//! /dev/video19: OUTPUT = `HEVC` (Annex-B byte stream, any chunking), CAPTURE = linear NV12 (the
//! decoder block writes SAND128 column layout, converted per frame). That is what FFmpeg's
//! `hevc_v4l2m2m` and Firefox's V4L2 probe need. The protocol (header parse -> SOURCE_CHANGE,
//! drain, dynamic resolution change, seek) lives in `m2m.rs`; here are the codec and the hardware.
//!
//! All parsing goes through `drivers::rpi_hevc::front` (pure, bounds-checked, fuzzed on the host).
//! Everything in this file that touches untrusted data is panic-free by construction: no unwrap,
//! no unchecked indexing, bounded queues. A hostile stream gives V4L2_BUF_FLAG_ERROR, never a fault.
#![deny(clippy::indexing_slicing, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::m2m::{self, CtrlDef, Frame, M2mDriver, StreamDec, StreamPush};
use super::*;
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::sync::atomic::AtomicBool;
use drivers::rpi_hevc::front::{desand_nv12, sand_layout, Backend, Front, Geom, PicJob, Sequencer, Ts};
use drivers::rpi_hevc::hw::{upload_cmds, Core, DmaBuf, PicBufs};
use drivers::rpi_hevc::job;


/// The decoder reaches memory below 4 GiB (IOMMU2 is in bypass).
const DMA_LIMIT: usize = 1 << 32;
/// Frames waiting for CAPTURE buffers per session (older ones are dropped beyond this).
const MAX_OUTQ: usize = 48;
/// Pooled frame buffers kept for reuse.
const POOL_MAX: usize = 40;
const CID_MIN_BUFFERS_FOR_CAPTURE: u32 = 0x0098_0927;

static CTRLS: [CtrlDef; 1] = [
    CtrlDef { id: CID_MIN_BUFFERS_FOR_CAPTURE, ty: 1, name: "Minimum Number of Capture Buffers",
              min: 1, max: 32, step: 1, def: 2, flags: 0x4, elem_size: 0 },
];

fn align(x: u32, a: u32) -> u32 { x.saturating_add(a - 1) / a * a }

// ── shared hardware ─────────────────────────────────────────────────────────

struct Shared {
    core: Core,
    cmds: Option<DmaBuf>,
    pu: Option<DmaBuf>,
    coeff: Option<DmaBuf>,
}

static HW: Mutex<Option<Shared>> = Mutex::new(None);
static HW_FAILED: AtomicBool = AtomicBool::new(false);
static POOL: Mutex<Vec<DmaBuf>> = Mutex::new(Vec::new());
/// Two decode sessions at a time (a `Sequencer` is ~250 KiB, so they are static).
static SEQS: [Mutex<Sequencer>; 2] = [Mutex::new(Sequencer::new()), Mutex::new(Sequencer::new())];
static SEQ_USED: [AtomicBool; 2] = [AtomicBool::new(false), AtomicBool::new(false)];

fn ensure_hw() -> bool {
    let mut g = HW.lock();
    if g.is_some() { return true; }
    if HW_FAILED.load(Ordering::Relaxed) { return false; }
    match drivers::rpi_hevc::hw::bring_up(mm::phys_to_virt(0)) {
        Some(core) => { *g = Some(Shared { core, cmds: None, pu: None, coeff: None }); true }
        None => { HW_FAILED.store(true, Ordering::Relaxed); false }
    }
}

/// A decoded picture (SAND128 plus the motion-vector side buffer); returns its memory to the pool.
struct FrameBuf {
    y: Option<DmaBuf>,
    mv: Option<DmaBuf>,
    geom: Geom,
}

impl FrameBuf {
    fn phys(&self) -> u64 { self.y.as_ref().map_or(0, |b| b.phys as u64) }
    fn mv_phys(&self) -> u64 { self.mv.as_ref().map_or(0, |b| b.phys as u64) }
}

impl Drop for FrameBuf {
    fn drop(&mut self) {
        let mut pool = POOL.lock();
        for b in [self.y.take(), self.mv.take()].into_iter().flatten() {
            if pool.len() < POOL_MAX { pool.push(b); } else { b.free(); }
        }
    }
}

fn pool_alloc(len: usize) -> Option<DmaBuf> {
    {
        let mut pool = POOL.lock();
        let want = (len.div_ceil(4096)).next_power_of_two() * 4096;
        if let Some(i) = pool.iter().position(|b| b.len == want) { return Some(pool.swap_remove(i)); }
    }
    DmaBuf::alloc(len, DMA_LIMIT)
}

/// Overflow canary in the last 64 bytes of a scratch buffer (the decoder lays rows out to the end of it).
const CANARY: u8 = 0xA5;

fn canary_arm(b: &mut DmaBuf) {
    let n = b.len;
    if let Some(t) = b.bytes_mut().get_mut(n.saturating_sub(64)..) { t.fill(CANARY); }
    b.flush();
}

fn canary_ok(b: &DmaBuf) -> bool {
    b.flush();
    b.bytes().get(b.len.saturating_sub(64)..).is_some_and(|t| t.iter().all(|&x| x == CANARY))
}

fn grow(slot: &mut Option<DmaBuf>, need: usize) -> bool {
    if slot.as_ref().is_some_and(|b| b.len >= need) { return true; }
    if let Some(b) = slot.take() { b.free(); }
    *slot = DmaBuf::alloc(need, DMA_LIMIT);
    slot.is_some()
}

// ── backend: stage, decode, output ──────────────────────────────────────────

struct Out { f: Arc<FrameBuf>, ts: Ts, err: bool }

struct HevcBe {
    frames: [Option<Arc<FrameBuf>>; 17],
    outq: VecDeque<Out>,
    staged: Option<DmaBuf>,
}

impl HevcBe {
    fn new() -> HevcBe { HevcBe { frames: core::array::from_fn(|_| None), outq: VecDeque::new(), staged: None } }
    fn unstage(&mut self) { if let Some(b) = self.staged.take() { b.free(); } }
}

impl Backend for HevcBe {
    fn stage(&mut self, nals: &[&[u8]], addrs: &mut Vec<u64>) -> bool {
        self.unstage();
        let total = nals.iter().fold(0usize, |a, n| a.saturating_add(n.len().saturating_add(63) & !63));
        if total == 0 || total > (64 << 20) { return false; }
        let Some(mut buf) = DmaBuf::alloc(total.saturating_add(64), DMA_LIMIT) else { return false };
        let phys = buf.phys as u64;
        let mut off = 0usize;
        {
            let bytes = buf.bytes_mut();
            for n in nals {
                let Some(dst) = bytes.get_mut(off..off.saturating_add(n.len())) else { buf.free(); return false };
                dst.copy_from_slice(n);
                addrs.push(phys.saturating_add(off as u64));
                off = off.saturating_add(n.len().saturating_add(63) & !63);
            }
        }
        buf.flush();
        self.staged = Some(buf);
        true
    }

    fn decode(&mut self, job: &PicJob) -> bool {
        let ok = self.decode_inner(job);
        self.unstage();
        ok
    }

    fn output(&mut self, slot: u8, _poc: i32, ts: Ts, err: bool, _g: &Geom) {
        let Some(f) = self.frames.get(usize::from(slot)).and_then(|f| f.clone()) else { return };
        if self.outq.len() >= MAX_OUTQ { self.outq.pop_front(); }
        self.outq.push_back(Out { f, ts, err });
    }
}

impl HevcBe {
    fn decode_inner(&mut self, job: &PicJob) -> bool {
        let slot = usize::from(job.slot);
        if slot >= self.frames.len() { return false; }
        let g = job.geom;
        if g.w == 0 || g.h == 0 || g.w > 4096 || g.h > 4096 { return false; }
        let (_cs, hh, bytes) = sand_layout(g.w, g.h);
        let (Some(y), mv) = (pool_alloc(bytes), if job.need_mv { pool_alloc((align(g.w, 64) as usize).saturating_mul((align(g.h, 64) >> 4) as usize)) } else { None }) else { return false };
        if job.need_mv && mv.is_none() { y.free(); return false; }
        let cur = Arc::new(FrameBuf { y: Some(y), mv, geom: g });
        let Some(staged) = self.staged.as_ref() else { return false };
        let _ = staged;
        let mut hwg = HW.lock();
        let Some(sh) = hwg.as_mut() else { return false };
        // Generous: the row strides come from these sizes and the decoder writes to the end of a row.
        let px = (g.w as usize).saturating_mul(g.h as usize);
        let (pu_b, co_b) = job::pu_coeff_sizes(g.w, g.h);
        let (pu_b, co_b) = (pu_b.saturating_mul(4).max(px), co_b.saturating_mul(2).max(px.saturating_mul(2)));
        let cmd_b = job.plan.cmds.len().saturating_mul(core::mem::size_of::<job::RpiCmd>()).saturating_add(4096);
        if !grow(&mut sh.pu, pu_b) || !grow(&mut sh.coeff, co_b) || !grow(&mut sh.cmds, cmd_b.max(1 << 18)) { return false; }
        if let Some(b) = sh.pu.as_mut() { canary_arm(b); }
        if let Some(b) = sh.coeff.as_mut() { canary_arm(b); }
        let (Some(pu), Some(coeff), Some(cmds)) = (sh.pu.as_ref(), sh.coeff.as_ref(), sh.cmds.as_mut()) else { return false };
        if !upload_cmds(cmds, &job.plan.cmds) { return false; }
        let cur_y = cur.phys();
        let chroma_off = (hh as u64).saturating_mul(128);
        let mut refs = [(cur_y, cur_y.saturating_add(chroma_off)); 16];
        for (r, f) in refs.iter_mut().zip(self.frames.iter()) {
            if let Some(f) = f { if f.geom.w == g.w && f.geom.h == g.h { *r = (f.phys(), f.phys().saturating_add(chroma_off)); } }
        }
        let col = job.plan.dpbno_col.and_then(|s| self.frames.get(s)).and_then(|f| f.as_ref()).map_or(0, |f| f.mv_phys());
        let (cs, _, _) = sand_layout(g.w, g.h);
        let bufs = PicBufs {
            cmds, pu, coeff, out_y: cur_y, out_c: cur_y.saturating_add(chroma_off),
            luma_stride: cs as u32, chroma_stride: cs as u32, refs,
            mv_base: if job.plan.mk_aux { cur.mv_phys() } else { 0 }, col_base: col, colmv_stride: align(g.w, 64),
        };
        let r = sh.core.run(&job.plan, &bufs, arch_aarch64::exception::serror_checkpoint);
        let (pu_ok, co_ok) = (sh.pu.as_ref().is_none_or(canary_ok), sh.coeff.as_ref().is_none_or(canary_ok));
        if !pu_ok || !co_ok || r.is_err() {
            drivers::pci::serial_debug(&alloc::format!("[hevcsf] {}x{} poc={} cmds={} pu_canary={} coeff_canary={} run={:?}\n",
                g.w, g.h, job.poc, job.plan.cmds.len(), pu_ok, co_ok, r));
        }
        drop(hwg);
        if let Some(f) = self.frames.get_mut(slot) { *f = Some(cur); }
        r.is_ok()
    }
}

// ── session ─────────────────────────────────────────────────────────────────

struct Session {
    front: Front,
    be: HevcBe,
    seq: Option<usize>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.be.unstage();
        self.be.frames = core::array::from_fn(|_| None);
        self.be.outq.clear();
        if let Some(i) = self.seq.take() { if let Some(u) = SEQ_USED.get(i) { u.store(false, Ordering::Release); } }
    }
}

impl Session {
    fn acquire(&mut self) -> Option<usize> {
        if let Some(i) = self.seq { return Some(i); }
        for (i, u) in SEQ_USED.iter().enumerate() {
            if u.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                if let Some(s) = SEQS.get(i) { s.lock().reset(); }
                self.seq = Some(i);
                return Some(i);
            }
        }
        None
    }

    fn conv(o: drivers::rpi_hevc::front::Outcome) -> StreamPush {
        StreamPush { source: o.source.map(|g| (g.vw, g.vh)), damaged: o.damaged }
    }
}

// SAFETY of Send: the DmaBuf handles are plain physical-address records.
unsafe impl Send for Session {}

impl StreamDec for Session {
    fn push(&mut self, data: &[u8], ts: (u64, u64), more: bool) -> StreamPush {
        let Some(i) = self.acquire() else { return StreamPush { source: None, damaged: true } };
        let Some(m) = SEQS.get(i) else { return StreamPush { source: None, damaged: true } };
        let mut g = m.lock();
        Self::conv(self.front.push(&mut g, data, ts, more, &mut self.be))
    }
    fn resume(&mut self) -> StreamPush {
        let Some(m) = self.seq.and_then(|i| SEQS.get(i)) else { return StreamPush::default() };
        let mut g = m.lock();
        Self::conv(self.front.resume(&mut g, &mut self.be))
    }
    fn has_backlog(&self) -> bool { self.front.has_backlog() }
    fn pending(&self) -> usize { self.be.outq.len() }
    fn take(&mut self, dst: &mut [u8], bpl: u32, coded_h: u32) -> Option<((u64, u64), bool)> {
        let o = self.be.outq.pop_front()?;
        if dst.is_empty() { return Some((o.ts, true)); }
        let Some(y) = o.f.y.as_ref() else { return Some((o.ts, true)) };
        y.flush();
        let g = o.f.geom;
        let (cs, hh, _) = sand_layout(g.w, g.h);
        let ok = desand_nv12(y.bytes(), cs, hh, &g, dst, bpl as usize, coded_h as usize);
        drivers::bcm2712_dma40::dcache_clean_inval(dst.as_ptr() as usize, dst.len());
        Some((o.ts, o.err || !ok))
    }
    fn drain(&mut self) {
        let Some(m) = self.seq.and_then(|i| SEQS.get(i)) else { return };
        let mut g = m.lock();
        let _ = self.front.drain(&mut g, &mut self.be);
    }
    fn reset(&mut self, full: bool) {
        if let Some(m) = self.seq.and_then(|i| SEQS.get(i)) { self.front.reset(&mut m.lock()); }
        self.be.outq.clear();
        if full { self.front.forget_geometry(); }
    }
    fn drop_output(&mut self) { self.be.outq.clear(); }
}

// ── the V4L2 node ───────────────────────────────────────────────────────────

struct HevcDec;
static HEVC: HevcDec = HevcDec;

impl M2mDriver for HevcDec {
    fn driver(&self) -> &'static str { "rpi-hevc-dec" }
    fn card(&self) -> &'static str { "rpi-hevc-dec (stateful)" }
    fn bus_info(&self) -> &'static str { "platform:rpi-hevc-dec" }
    fn stateless(&self) -> bool { false }
    fn coded_fourcc(&self) -> u32 { u32::from_le_bytes(*b"HEVC") }
    fn coded_desc(&self) -> &'static str { "HEVC" }
    fn ctrls(&self) -> &'static [CtrlDef] { &CTRLS }
    fn out_size(&self, w: u32, h: u32) -> u32 { (w.saturating_mul(h) / 8 * 3).clamp(1 << 20, 4 << 20) }
    fn cap_layout(&self, w: u32, h: u32) -> (u32, u32, u32, u32) {
        let (bpl, ah) = (align(w, 64), align(h, 16));
        (bpl, bpl.saturating_mul(ah).saturating_mul(3) / 2, align(w, 16), ah)
    }
    fn parse(&self, _src: &[u8], _params: Option<&[u8]>) -> Option<Frame> { None }
    fn render(&self, _f: &Frame, _dst: &mut [u8], _bpl: u32, _coded_h: u32) {}
    fn streaming(&self) -> bool { true }
    fn open_stream(&self) -> Option<Box<dyn StreamDec>> {
        if !ensure_hw() { return None; }
        Some(Box::new(Session { front: Front::new(), be: HevcBe::new(), seq: None }))
    }
}

pub(super) fn init(_port: u32) {
    let off = crate::boot_cmdline().unwrap_or("").split_ascii_whitespace().any(|t| t == "hevc.v4l2=0");
    if off { return; }
    m2m::register(DEV_HEVC_SF, &HEVC);
    register_node("/dev/video19", DEV_HEVC_SF, VIDEO_MAJOR, 19);
}
