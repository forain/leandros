//! `rpi-hevc-dec`: the Pi 5 HEVC decoder as a Linux-style STATEFUL V4L2 decoder.
//!
//! /dev/video20 (the stateless node keeps Linux's /dev/video19): OUTPUT = `HEVC` (Annex-B byte stream, any chunking), CAPTURE = linear NV12, P010 for a 10-bit stream with `hevc.main10=2` (the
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
use core::sync::atomic::{AtomicBool, AtomicUsize};
use drivers::rpi_hevc::front::{desand_nv12, desand_p010, frame_layout, Backend, Front, Geom, PicJob, Sequencer, Ts};
use super::hevc_core::{self, upload_cmds, Core, DmaBuf, PicBufs, RunError};
use drivers::rpi_hevc::{job, sand30, sizing};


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

static HW: sched::ksync::KMutex<Option<Shared>> = sched::ksync::KMutex::new(None);
static HW_FAILED: AtomicBool = AtomicBool::new(false);
/// Buffers of finished frames, each with the session that filled it.
static POOL: Mutex<Vec<(u64, DmaBuf)>> = Mutex::new(Vec::new());
static NEXT_SESSION: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);
/// Open sessions, at most `MAX_SESSIONS`: they share the one decoder picture by picture, and each holds up to 17 frames.
static SESSIONS: AtomicUsize = AtomicUsize::new(0);
const MAX_SESSIONS: usize = 8;

/// A new `Sequencer` on the heap. It is ~250 KiB, too large for a kernel stack, so it is copied from a static one.
/// `None`: no memory.
fn new_sequencer() -> Option<Box<Sequencer>> {
    struct Template(Sequencer);
    // SAFETY: never written, only read as bytes.
    unsafe impl Sync for Template {}
    static TEMPLATE: Template = Template(Sequencer::new());
    let layout = core::alloc::Layout::new::<Sequencer>();
    // SAFETY: `layout` is that of `Sequencer` (not zero-sized). It holds no pointer to itself or to the heap, so a copy of
    // the bytes of a new one is a new one.
    unsafe {
        let p = alloc::alloc::alloc(layout) as *mut Sequencer;
        if p.is_null() { return None; }
        core::ptr::copy_nonoverlapping(&TEMPLATE.0, p, 1);
        Some(Box::from_raw(p))
    }
}

fn ensure_hw() -> bool {
    let mut g = HW.lock();
    if g.is_some() { return true; }
    if HW_FAILED.load(Ordering::Relaxed) { return false; }
    match hevc_core::bring_up() {
        Some(core) => { *g = Some(Shared { core, cmds: None, pu: None, coeff: None }); true }
        None => { HW_FAILED.store(true, Ordering::Relaxed); false }
    }
}

/// A decoded picture (SAND128 plus the motion-vector side buffer); returns its memory to the pool.
struct FrameBuf {
    y: Option<DmaBuf>,
    mv: Option<DmaBuf>,
    geom: Geom,
    session: u64,
}

impl FrameBuf {
    fn phys(&self) -> u64 { self.y.as_ref().map_or(0, |b| b.phys as u64) }
    fn mv_phys(&self) -> u64 { self.mv.as_ref().map_or(0, |b| b.phys as u64) }
}

/// Bytes of all frame and mv buffers of all sessions, pooled ones included (whole blocks); at most `frame_limit()`.
static FRAME_MEM: AtomicUsize = AtomicUsize::new(0);

fn frame_limit() -> usize { sizing::frame_limit(mm::buddy::total_pages().saturating_mul(4096)) }

/// `FRAME_MEM` without the pool, whose buffers can be given up.
fn frames_in_use() -> usize {
    let pooled = POOL.lock().iter().fold(0usize, |a, (_, b)| a.saturating_add(4096usize << b.order));
    FRAME_MEM.load(Ordering::Acquire).saturating_sub(pooled)
}

/// Free a buffer that `pool_alloc` made.
fn frame_free(b: DmaBuf) {
    FRAME_MEM.fetch_sub(4096usize << b.order, Ordering::AcqRel);
    b.free();
}

impl Drop for FrameBuf {
    fn drop(&mut self) {
        let mut pool = POOL.lock();
        for b in [self.y.take(), self.mv.take()].into_iter().flatten() {
            if pool.len() < POOL_MAX { pool.push((self.session, b)); } else { frame_free(b); }
        }
    }
}

/// Pooled frame/mv buffers are matched on their page-rounded usable length and their name. One that
/// `session` filled itself comes back as it is, any other one zeroed. `None`: no memory, or the frames of all sessions
/// would need more than `frame_limit()` even without the pool.
fn pool_alloc(len: usize, name: &'static str, session: u64) -> Option<DmaBuf> {
    let found = {
        let mut pool = POOL.lock();
        let want = sizing::align_up(len.max(1), 4096);
        let fits = |b: &DmaBuf| b.len == want && b.name == name;
        pool.iter().position(|(s, b)| *s == session && fits(b)).or_else(|| pool.iter().position(|(_, b)| fits(b))).map(|i| pool.swap_remove(i))
    };
    let Some((owner, mut b)) = found else {
        let (bytes, max) = (sizing::block_bytes(len), frame_limit());
        while FRAME_MEM.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(bytes).filter(|n| *n <= max)).is_err() {
            let old = POOL.lock().pop();
            let Some((_, old)) = old else {
                trace("[hevcsf] the frames of all sessions are at their limit\n");
                return None;
            };
            frame_free(old);
        }
        let b = DmaBuf::alloc_named(len, DMA_LIMIT, name);
        if b.is_none() { FRAME_MEM.fetch_sub(bytes, Ordering::AcqRel); }
        return b;
    };
    if owner != session {
        b.bytes_mut().fill(0);
        b.flush();
    }
    Some(b)
}

/// Make `slot` at least `need` bytes (never shrinks). The hardware must be idle (or the buffer leaked).
fn grow(slot: &mut Option<DmaBuf>, need: usize, name: &'static str) -> bool {
    if slot.as_ref().is_some_and(|b| b.len >= need) { return true; }
    if let Some(b) = slot.take() { b.free(); }
    *slot = DmaBuf::alloc_named(need, DMA_LIMIT, name);
    if slot.is_none() { drivers::pci::serial_debug(&alloc::format!("[hevcsf] grow({}) {} bytes: no DMA memory\n", name, need)); }
    slot.is_some()
}

/// Per-picture decode trace (`hevc.trace=1` on the kernel command line); off by default.
static TRACE: AtomicBool = AtomicBool::new(false);
fn trace(msg: &str) { if TRACE.load(Ordering::Relaxed) { drivers::pci::serial_debug(msg); } }

/// `hevc.main10=2`: 10-bit streams are decoded, into P010. Not with `=1` (the stateless node alone): FFmpeg's V4L2 wrapper sets no
/// chroma pointer for P010 in one plane and crashes, where a refused stream is decoded in software.
static MAIN10: AtomicBool = AtomicBool::new(false);
const FOURCC_P010: u32 = u32::from_le_bytes(*b"P010");
/// What a 10-bit stream is decoded into; an 8-bit one gives the default, NV12.
static FORMATS_10: [(u32, &str); 1] = [(FOURCC_P010, "10-bit Y/UV 4:2:0")];

// ── backend: stage, decode, output ──────────────────────────────────────────

struct Out { f: Arc<FrameBuf>, ts: Ts, err: bool }

struct HevcBe {
    frames: [Option<Arc<FrameBuf>>; 17],
    outq: VecDeque<Out>,
    staged: Option<DmaBuf>,
    /// The hardware may still be writing (timeout/overrun): nothing it was given is ever freed.
    leaked: bool,
    /// Names this session's buffers in `POOL`.
    session: u64,
}

impl HevcBe {
    fn new() -> HevcBe { HevcBe { session: NEXT_SESSION.fetch_add(1, Ordering::Relaxed), frames: core::array::from_fn(|_| None), outq: VecDeque::new(), staged: None, leaked: false } }
    fn unstage(&mut self) { if let Some(b) = self.staged.take() { b.free(); } }
}

impl Backend for HevcBe {
    fn stage(&mut self, nals: &[&[u8]], addrs: &mut Vec<u64>) -> bool {
        self.unstage();
        // Nothing is allocated for a decoder that is off.
        if self.leaked { return false; }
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
        trace(&alloc::format!("[hevcsf] decode {}x{} poc={} cmds={}\n", job.geom.w, job.geom.h, job.poc, job.plan.cmds.len()));
        let ok = self.decode_inner(job);
        trace(&alloc::format!("[hevcsf] decode done ok={}\n", ok));
        // After a timeout/overrun the hardware may still read the staged bitstream: leak it.
        if self.leaked { if let Some(b) = self.staged.take() { core::mem::forget(b); } }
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
        if slot >= self.frames.len() || self.staged.is_none() { return false; }
        let g = job.geom;
        if g.w == 0 || g.h == 0 || g.w > 4096 || g.h > 4096 { return false; }
        let (cs, hh, bytes) = frame_layout(&g);
        let Some(y) = pool_alloc(bytes, "frame", self.session) else { return false };
        let mv = if job.need_mv { pool_alloc(sizing::colmv_picsize(g.w, g.h), "mv", self.session) } else { None };
        if job.need_mv && mv.is_none() { frame_free(y); return false; }
        let cur = Arc::new(FrameBuf { y: Some(y), mv, geom: g, session: self.session });
        let mut hwg = HW.lock();
        let Some(sh) = hwg.as_mut() else { return false };
        let (pu_b, co_b) = sizing::pu_coeff_sizes(if g.ten { sand30::linux_width(g.w) } else { g.w }, g.h);
        let cmd_b = job.plan.cmds.len().saturating_mul(core::mem::size_of::<job::RpiCmd>()).saturating_add(4096);
        if !grow(&mut sh.pu, pu_b, "pu") || !grow(&mut sh.coeff, co_b, "coeff") || !grow(&mut sh.cmds, cmd_b.max(1 << 18), "cmds") { return false; }
        let Some(cmds) = sh.cmds.as_mut() else { return false };
        if !upload_cmds(cmds, &job.plan.cmds) { return false; }
        let cur_y = cur.phys();
        let chroma_off = (hh as u64).saturating_mul(128);
        let mut refs = [(cur_y, cur_y.saturating_add(chroma_off)); 16];
        for (r, f) in refs.iter_mut().zip(self.frames.iter()) {
            if let Some(f) = f { if f.geom.same_frame(&g) { *r = (f.phys(), f.phys().saturating_add(chroma_off)); } }
        }
        // A missing picture (or one of another size) is replaced by the current one, as in `refs`.
        let col = job.plan.dpbno_col.map_or(0, |s| self.frames.get(s).and_then(|f| f.as_ref())
            .filter(|f| f.geom.same_frame(&g)).map_or(0, |f| f.mv_phys()));
        let col = if col == 0 && job.plan.dpbno_col.is_some() { cur.mv_phys() } else { col };
        let mut result = Ok(());
        for attempt in 0..8 {
            let (Some(pu), Some(coeff), Some(cmds)) = (sh.pu.as_ref(), sh.coeff.as_ref(), sh.cmds.as_ref()) else { return false };
            let extra: Vec<&DmaBuf> = [cur.y.as_ref(), cur.mv.as_ref()].into_iter().flatten().collect();
            let bufs = PicBufs {
                cmds, pu, coeff, out_y: cur_y, out_c: cur_y.saturating_add(chroma_off),
                luma_stride: cs as u32, chroma_stride: cs as u32, refs,
                mv_base: if job.plan.mk_aux { cur.mv_phys() } else { 0 }, col_base: col, colmv_stride: align(g.w, 64),
                extra: &extra, direct_len: 0, direct_guard: 0,
            };
            result = hevc_core::run(&sh.core, &job.plan, &bufs);
            drop(extra);
            trace(&alloc::format!("[hevcsf] run attempt={} pu={} coeff={} -> {:?}\n", attempt, pu.len, coeff.len, result));
            // As Linux: an exhausted stream grows one step and phase 1 runs again (the hardware is idle).
            // A retry that stops early again with a status bit set (hardware reports 4 on the second pass of
            // a high-bitrate picture) is an exhausted stream too: grow both and run phase 1 again.
            let (ex_pu, ex_co) = match result {
                Err(RunError::Exhausted { pu, coeff }) => (pu, coeff),
                Err(RunError::Phase1Status(_, _, st)) if attempt > 0 && st & 0x1c != 0 => (true, true),
                _ => break,
            };
            if attempt == 7 { break; }
            let (np, nc) = (sizing::next_size(sh.pu.as_ref().map_or(0, |b| b.len)), sizing::next_size(sh.coeff.as_ref().map_or(0, |b| b.len)));
            let ok = (!ex_pu || (np <= sizing::SCRATCH_MAX && grow(&mut sh.pu, np, "pu")))
                && (!ex_co || (nc <= sizing::SCRATCH_MAX && grow(&mut sh.coeff, nc, "coeff")));
            trace(&alloc::format!("[hevcsf] grow after Exhausted: pu {} coeff {} ok={}\n", np, nc, ok));
            if !ok { break; }
        }
        if let Err(e) = &result {
            drivers::pci::serial_debug(&alloc::format!("[hevcsf] {}x{} poc={} cmds={} run={:?}\n", g.w, g.h, job.poc, job.plan.cmds.len(), e));
            if matches!(e, RunError::Phase1Timeout(_) | RunError::Phase2Timeout(_) | RunError::Overrun(_)) {
                // The hardware may still write to any buffer it was given: never free or reuse them.
                self.leaked = true;
                for b in [sh.pu.take(), sh.coeff.take(), sh.cmds.take()].into_iter().flatten() { core::mem::forget(b); }
                core::mem::forget(cur);
                return false;
            }
        }
        drop(hwg);
        if let Some(f) = self.frames.get_mut(slot) { *f = Some(cur); }
        result.is_ok()
    }
}

// ── session ─────────────────────────────────────────────────────────────────

struct Session {
    front: Front,
    be: HevcBe,
    seq: Box<Sequencer>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.be.unstage();
        self.be.frames = core::array::from_fn(|_| None);
        self.be.outq.clear();
        SESSIONS.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Session {
    /// EBUSY: too many are open. ENOMEM: no memory for its state.
    fn open() -> Result<Session, isize> {
        if SESSIONS.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| if n < MAX_SESSIONS { Some(n + 1) } else { None }).is_err() { return Err(EBUSY); }
        let Some(seq) = new_sequencer() else {
            SESSIONS.fetch_sub(1, Ordering::AcqRel);
            return Err(ENOMEM);
        };
        let mut front = Front::new();
        front.set_main10(MAIN10.load(Ordering::Relaxed));
        Ok(Session { front, be: HevcBe::new(), seq })
    }

    fn conv(o: drivers::rpi_hevc::front::Outcome) -> StreamPush {
        StreamPush { source: o.source.map(|g| (g.vw, g.vh)), damaged: o.damaged }
    }
}

// SAFETY of Send: the DmaBuf handles are plain physical-address records.
unsafe impl Send for Session {}

impl StreamDec for Session {
    fn push(&mut self, data: &[u8], ts: (u64, u64), more: bool) -> StreamPush {
        trace(&alloc::format!("[hevcsf] push {} bytes more={}\n", data.len(), more));
        let o = self.front.push(&mut self.seq, data, ts, more, &mut self.be);
        trace(&alloc::format!("[hevcsf] push done damaged={} pending={}\n", o.damaged, self.be.outq.len()));
        Self::conv(o)
    }
    fn resume(&mut self) -> StreamPush { Self::conv(self.front.resume(&mut self.seq, &mut self.be)) }
    fn has_backlog(&self) -> bool { self.front.has_backlog() }
    fn pending(&self) -> usize { self.be.outq.len() }
    fn take(&mut self, dst: &mut [u8], bpl: u32, coded_h: u32) -> Option<((u64, u64), bool)> {
        let o = self.be.outq.pop_front()?;
        // A picture that failed has no image to show: the buffer goes out empty, with the error flag.
        if dst.is_empty() || o.err { return Some((o.ts, true)); }
        let Some(y) = o.f.y.as_ref() else { return Some((o.ts, true)) };
        y.flush();
        let g = o.f.geom;
        let (cs, hh, _) = frame_layout(&g);
        let conv = if g.ten { desand_p010 } else { desand_nv12 };
        let ok = conv(y.bytes(), cs, hh, &g, dst, bpl as usize, coded_h as usize);
        drivers::bcm2712_dma40::dcache_clean_inval(dst.as_ptr() as usize, dst.len());
        Some((o.ts, !ok))
    }
    fn drain(&mut self) {
        trace("[hevcsf] drain\n");
        let _ = self.front.drain(&mut self.seq, &mut self.be);
        trace(&alloc::format!("[hevcsf] drain done pending={}\n", self.be.outq.len()));
    }
    fn reset(&mut self, full: bool) {
        self.front.reset(&mut self.seq);
        self.be.outq.clear();
        if full { self.front.forget_geometry(); }
    }
    fn drop_output(&mut self) { self.be.outq.clear(); }
    /// ENOMEM: the other sessions leave no room for a picture and a reference of the announced size.
    fn cap_ready(&self) -> Result<(), isize> {
        let Some(g) = self.front.announced() else { return Ok(()) };
        if self.be.frames.iter().flatten().any(|f| f.geom.same_frame(&g)) { return Ok(()); }
        let (_, _, bytes) = frame_layout(&g);
        let one = sizing::block_bytes(bytes).saturating_add(sizing::block_bytes(sizing::colmv_picsize(g.w, g.h)));
        if frames_in_use().saturating_add(one.saturating_mul(2)) <= frame_limit() { Ok(()) } else { Err(ENOMEM) }
    }
    fn cap_formats(&self) -> Option<&'static [(u32, &'static str)]> { self.front.announced().filter(|g| g.ten).map(|_| &FORMATS_10[..]) }
}

// ── the V4L2 node ───────────────────────────────────────────────────────────

struct HevcDec;
static HEVC: HevcDec = HevcDec;

impl M2mDriver for HevcDec {
    fn driver(&self) -> &'static str { "rpi-hevc-dec" }
    fn card(&self) -> &'static str { "rpi-hevc-dec (stateful)" }
    fn bus(&self) -> &'static str { "platform:rpi-hevc-dec" }
    fn stateless(&self) -> bool { false }
    fn coded_fourcc(&self) -> u32 { u32::from_le_bytes(*b"HEVC") }
    fn coded_desc(&self) -> &'static str { "HEVC" }
    fn ctrls(&self) -> &'static [CtrlDef] { &CTRLS }
    // Room for a whole high-bitrate access unit, scaled for the maximum resolution like Linux stateful decoders
    // (a client that opens at 16x16 and never resizes, rpi-ffmpeg9, still sends 1.1 MB intra pictures: it must not
    // be limited to 1 MiB). A larger client sizeimage is honoured in S_FMT.
    fn out_size(&self, w: u32, h: u32) -> u32 { (w.saturating_mul(h) / 2 * 3).clamp(4 << 20, 16 << 20) }
    fn cap_layout(&self, w: u32, h: u32) -> (u32, u32, u32, u32) {
        let (bpl, ah) = (align(w, 64), align(h, 16));
        (bpl, bpl.saturating_mul(ah).saturating_mul(3) / 2, align(w, 16), ah)
    }
    fn cap_layout_for(&self, fourcc: u32, w: u32, h: u32) -> (u32, u32, u32, u32) {
        let (bpl, size, aw, ah) = self.cap_layout(w, h);
        if fourcc == FOURCC_P010 { (bpl.saturating_mul(2), size.saturating_mul(2), aw, ah) } else { (bpl, size, aw, ah) }
    }
    fn parse(&self, _src: &[u8], _params: Option<&[u8]>) -> Option<Frame> { None }
    fn render(&self, _f: &Frame, _dst: &mut [u8], _bpl: u32, _coded_h: u32) {}
    fn streaming(&self) -> bool { true }
    fn open_stream(&self) -> Result<Box<dyn StreamDec>, isize> {
        if !ensure_hw() { return Err(ENODEV); }
        Ok(Box::new(Session::open()?))
    }
}

pub(super) fn init(_port: u32) {
    let off = crate::boot_cmdline().unwrap_or("").split_ascii_whitespace().any(|t| t == "hevc.v4l2=0");
    if off { return; }
    TRACE.store(crate::boot_cmdline().unwrap_or("").split_ascii_whitespace().any(|t| t == "hevc.trace=1"), Ordering::Relaxed);
    MAIN10.store(crate::boot_cmdline().unwrap_or("").split_ascii_whitespace().any(|t| t == "hevc.main10=2"), Ordering::Relaxed);
    m2m::register(DEV_HEVC_SF, &HEVC);
    register_node("/dev/video20", DEV_HEVC_SF, VIDEO_MAJOR, 20);
}
