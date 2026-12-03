//! V4L2 memory-to-memory framework (Linux `v4l2-mem2mem` semantics).
//!
//! Each open of a node is a context with an OUTPUT queue (coded data in) and
//! a CAPTURE queue (frames out). Both the single-plane and the `_MPLANE`
//! buffer types are accepted. Jobs run when both queues have a buffer ready
//! (`schedule`); a driver implements [`M2mDriver`] and calls [`register`].
//!
//! Stateful decoders follow dev-decoder.rst: header parse -> SOURCE_CHANGE ->
//! CAPTURE setup -> decode, drain with VIDIOC_DECODER_CMD (last CAPTURE buffer
//! carries V4L2_BUF_FLAG_LAST, DQBUF then fails with EPIPE, EOS event),
//! seek by STREAMOFF/ON of OUTPUT, dynamic resolution change. Stateless
//! decoders take one OUTPUT buffer plus the request's controls per job, only
//! through the request API (media.rs).

use super::*;
use super::event::*;
use super::media::{request_of_fd, ReqState, REQS};
use super::mem::Mem;
use alloc::boxed::Box;
use alloc::collections::VecDeque;

const T_CAP: u32 = 1;
const T_OUT: u32 = 2;
const T_CAP_MP: u32 = 9;
const T_OUT_MP: u32 = 10;

const VIDIOC_QUERYCAP: usize = 0x8068_5600;
const VIDIOC_ENUM_FMT: usize = 0xC040_5602;
const VIDIOC_G_FMT: usize = 0xC0D0_5604;
const VIDIOC_S_FMT: usize = 0xC0D0_5605;
const VIDIOC_REQBUFS: usize = 0xC014_5608;
const VIDIOC_QUERYBUF: usize = 0xC058_5609;
const VIDIOC_QBUF: usize = 0xC058_560F;
const VIDIOC_EXPBUF: usize = 0xC040_5610;
const VIDIOC_DQBUF: usize = 0xC058_5611;
const VIDIOC_STREAMON: usize = 0x4004_5612;
const VIDIOC_STREAMOFF: usize = 0x4004_5613;
const VIDIOC_G_CTRL: usize = 0xC008_561B;
const VIDIOC_S_CTRL: usize = 0xC008_561C;
const VIDIOC_QUERYCTRL: usize = 0xC044_5624;
const VIDIOC_G_CROP: usize = 0xC014_563B;
const VIDIOC_TRY_FMT: usize = 0xC0D0_5640;
const VIDIOC_ENUM_FRAMESIZES: usize = 0xC02C_564A;
const VIDIOC_G_EXT_CTRLS: usize = 0xC020_5647;
const VIDIOC_S_EXT_CTRLS: usize = 0xC020_5648;
const VIDIOC_TRY_EXT_CTRLS: usize = 0xC020_5649;
const VIDIOC_G_SELECTION: usize = 0xC040_565E;
const VIDIOC_CREATE_BUFS: usize = 0xC100_565C;
const VIDIOC_PREPARE_BUF: usize = 0xC058_565D;
const VIDIOC_DECODER_CMD: usize = 0xC048_5660;
const VIDIOC_TRY_DECODER_CMD: usize = 0xC048_5661;
const VIDIOC_QUERY_EXT_CTRL: usize = 0xC0E8_5667;

const MEMORY_MMAP: u32 = 1;
const FIELD_NONE: u32 = 1;
const BUF_FLAG_QUEUED: u32 = 0x2;
const BUF_FLAG_DONE: u32 = 0x4;
const BUF_FLAG_ERROR: u32 = 0x40;
const BUF_FLAG_IN_REQUEST: u32 = 0x80;
const BUF_FLAG_TIMESTAMP_COPY: u32 = 0x4000;
const BUF_FLAG_LAST: u32 = 0x10_0000;
const BUF_FLAG_REQUEST_FD: u32 = 0x80_0000;
const BUF_CAP_MMAP: u32 = 0x1;
const BUF_CAP_REQUESTS: u32 = 0x8;
const BUF_CAP_ORPHANED: u32 = 0x10;
const CAP_M2M_MPLANE: u32 = 0x4000;
const CAP_STREAMING: u32 = 0x0400_0000;
const CAP_DEVICE_CAPS: u32 = 0x8000_0000;
const WHICH_REQUEST_VAL: u32 = 0x0F01_0000;
const WHICH_DEF_VAL: u32 = 0x0F00_0000;
const CTRL_FLAG_NEXT_CTRL: u32 = 0x8000_0000;
const CTRL_FLAG_NEXT_COMPOUND: u32 = 0x4000_0000;
const CTRL_FLAG_HAS_PAYLOAD: u32 = 0x100;
const CTRL_FLAG_DYNAMIC_ARRAY: u32 = 0x800;
const ERANGE: isize = -34;

pub(crate) const FOURCC_NV12: u32 = 0x3231_564E;
const MAX_BUFS: usize = 32;
const OFF_SHIFT: usize = 26;
const MAX_DIM: u32 = 4096;

/// Decoded-frame description a driver reports for one coded buffer.
#[derive(Clone, Copy)]
pub(crate) struct Frame { pub w: u32, pub h: u32, pub seq: u32 }

/// One control of a driver.
pub(crate) struct CtrlDef {
    pub id: u32,
    /// V4L2_CTRL_TYPE_*: 1 = integer, 0x100 = U8 compound array.
    pub ty: u32,
    pub name: &'static str,
    pub min: i64,
    pub max: i64,
    pub step: u64,
    pub def: i64,
    pub flags: u32,
    /// Payload bytes of a compound control (0 for a plain integer).
    pub elem_size: u32,
}

/// What a decoder driver provides to the framework.
pub(crate) trait M2mDriver: Sync {
    fn driver(&self) -> &'static str;
    fn card(&self) -> &'static str;
    fn stateless(&self) -> bool;
    fn coded_fourcc(&self) -> u32;
    fn coded_desc(&self) -> &'static str;
    fn ctrls(&self) -> &'static [CtrlDef];
    /// Largest coded OUTPUT buffer for a stream of `w`x`h`.
    fn out_size(&self, w: u32, h: u32) -> u32;
    /// CAPTURE layout of NV12 `w`x`h`: (bytesperline, sizeimage, coded width, coded height).
    fn cap_layout(&self, w: u32, h: u32) -> (u32, u32, u32, u32);
    /// Parse one coded buffer (`params` = the stateless control payload).
    fn parse(&self, src: &[u8], params: Option<&[u8]>) -> Option<Frame>;
    /// "Decode" `f` into a CAPTURE buffer laid out as `cap_layout` says.
    fn render(&self, f: &Frame, dst: &mut [u8], bpl: u32, coded_h: u32);
    /// The compound control carrying per-request parameters (stateless).
    fn params_ctrl(&self) -> u32 { 0 }
    /// `bus_info` of VIDIOC_QUERYCAP.
    fn bus(&self) -> &'static str { if self.stateless() { "platform:vdec-test-stateless" } else { "platform:vdec-test" } }
    /// A real decoder: coded bytes in, frames out later and in display order (see [`StreamDec`]).
    fn streaming(&self) -> bool { false }
    /// A fresh decode session for one open (only called when `streaming()`).
    /// An errno (negative) fails the open: EBUSY when every hardware session is taken.
    fn open_stream(&self) -> Result<Box<dyn StreamDec>, isize> { Err(ENODEV) }
    /// First open of the node: bring hardware up. An errno (negative) fails the open.
    fn open(&self) -> Result<(), isize> { Ok(()) }
    /// A context closed or its CAPTURE buffers were freed: drop per-open decoder state.
    fn release(&self, _open: u32) {}
    /// CAPTURE pixel formats, preferred first: (fourcc, description).
    fn cap_formats(&self) -> &'static [(u32, &'static str)] { &[(FOURCC_NV12, "Y/UV 4:2:0")] }
    /// CAPTURE layout for one of `cap_formats`: (bytesperline, sizeimage, width, height).
    fn cap_layout_for(&self, _fourcc: u32, w: u32, h: u32) -> (u32, u32, u32, u32) { self.cap_layout(w, h) }
    /// The driver decodes whole requests itself through `decode` (stateless hardware decoders).
    fn hooked(&self) -> bool { false }
    /// Decode one request into the CAPTURE buffer; false = the frame failed.
    fn decode(&self, _j: &mut DecodeJob) -> bool { false }
}

/// One request of a `hooked` stateless decoder.
pub(crate) struct DecodeJob<'a> {
    pub open: u32,
    /// OUTPUT buffer payload.
    pub src: &'a [u8],
    /// Controls of the request over the context's current values.
    pub ctrls: &'a [(u32, Vec<u8>)],
    pub cap_idx: usize,
    /// Timestamp (ns) of the frame each CAPTURE buffer last held, by index.
    pub cap_ts: &'a [u64],
    pub dst: &'a mut [u8],
    pub fourcc: u32,
    pub bpl: u32,
    pub w: u32,
    pub h: u32,
}

/// What a streaming decoder reports for one chunk of coded bytes.
#[derive(Clone, Copy, Default)]
pub(crate) struct StreamPush {
    /// The stream geometry changed (or was found): visible width/height. The remainder of the
    /// stream is held by the decoder until `resume`.
    pub source: Option<(u32, u32)>,
    /// The chunk was malformed or could not be decoded (OUTPUT buffer gets V4L2_BUF_FLAG_ERROR).
    pub damaged: bool,
}

/// A decoder session whose output is decoupled from its input (Linux stateful decoder model).
pub(crate) trait StreamDec: Send {
    /// One OUTPUT buffer's bytes. `more`: the buffer is full, the last NAL may continue.
    fn push(&mut self, data: &[u8], ts: (u64, u64), more: bool) -> StreamPush;
    /// Continue after a source change once CAPTURE is set up.
    fn resume(&mut self) -> StreamPush;
    fn has_backlog(&self) -> bool;
    /// Frames waiting for a CAPTURE buffer.
    fn pending(&self) -> usize;
    /// Convert the next frame into `dst` (`bpl` bytes per line, `coded_h` luma lines): (timestamp, error).
    fn take(&mut self, dst: &mut [u8], bpl: u32, coded_h: u32) -> Option<((u64, u64), bool)>;
    /// End of stream: decode what is pending and release every frame.
    fn drain(&mut self);
    /// Seek (STREAMOFF of OUTPUT): drop all state in flight; `full` also forgets the announced format.
    fn reset(&mut self, full: bool);
    /// Drop frames not yet delivered (STREAMOFF of CAPTURE).
    fn drop_output(&mut self);
}


impl DecodeJob<'_> {
    pub fn ctrl(&self, id: u32) -> Option<&[u8]> { self.ctrls.iter().find(|(i, _)| *i == id).map(|(_, v)| v.as_slice()) }
}

static DRIVERS: Mutex<[Option<&'static dyn M2mDriver>; 8]> = Mutex::new([None; 8]);

/// Attach a driver to node `dev_id` (DEV_VDEC / DEV_VDEC_SL / DEV_HEVC).
pub(crate) fn register(dev_id: u32, drv: &'static dyn M2mDriver) {
    if let Some(s) = DRIVERS.lock().get_mut(dev_id as usize - 1) { *s = Some(drv); }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BState { Dequeued, InRequest, Queued, Done }

struct Buf {
    mem: Mem,
    st: BState,
    used: u32,
    flags: u32,
    seq: u32,
    ts_sec: u64,
    ts_usec: u64,
    req: u32,
}

struct Queue {
    mp: bool,
    fourcc: u32,
    w: u32,
    h: u32,
    bpl: u32,
    size: u32,
    bufs: Vec<Buf>,
    ready: VecDeque<u32>,
    done: VecDeque<u32>,
    streaming: bool,
    last_dq: bool,
    seq: u32,
}

impl Queue {
    fn new(fourcc: u32) -> Queue {
        Queue { mp: true, fourcc, w: 0, h: 0, bpl: 0, size: 0, bufs: Vec::new(), ready: VecDeque::new(),
                done: VecDeque::new(), streaming: false, last_dq: false, seq: 0 }
    }
    /// Cancel everything: every buffer returns to the application side.
    fn stop(&mut self) {
        self.streaming = false;
        self.ready.clear();
        self.done.clear();
        self.last_dq = false;
        for b in &mut self.bufs {
            b.st = BState::Dequeued;
            b.flags = 0;
            b.req = 0;
        }
    }
    fn free(&mut self) {
        self.stop();
        for b in self.bufs.drain(..) { b.mem.release(); }
    }
    fn busy_bufs(&self) -> bool { self.bufs.iter().any(|b| b.st != BState::Dequeued) }
}

struct Ctx {
    open: u32,
    dev: u32,
    drv: &'static dyn M2mDriver,
    out: Queue,
    cap: Queue,
    ev: EventQ,
    /// Stream dimensions known (stateful: header parsed; stateless: S_FMT).
    known: bool,
    vis_w: u32,
    vis_h: u32,
    /// A SOURCE_CHANGE needs CAPTURE to be (re)started before decoding goes on.
    need_cap: bool,
    draining: bool,
    stopped: bool,
    /// A LAST buffer is owed but no CAPTURE buffer was available.
    pending_last: bool,
    eos_after_last: bool,
    cur: Vec<(u32, Vec<u8>)>,
    /// Streaming decoder session (real hardware decoders).
    sd: Option<Box<dyn StreamDec>>,
    /// A source change is waiting for the frames of the old format to be delivered.
    reconf: Option<(u32, u32)>,
}

/// A sleeping lock: a decode (which waits for the hardware interrupt) runs with it held.
static CTXS: sched::ksync::KMutex<Vec<Ctx>> = sched::ksync::KMutex::new(Vec::new());

fn find(l: &mut Vec<Ctx>, open: u32) -> Option<&mut Ctx> { l.iter_mut().find(|c| c.open == open) }

fn which(ty: u32) -> Option<(bool, bool)> {
    match ty { T_CAP => Some((false, false)), T_CAP_MP => Some((false, true)), T_OUT => Some((true, false)), T_OUT_MP => Some((true, true)), _ => None }
}

fn clamp_dim(v: u32) -> u32 { v.clamp(16, MAX_DIM) }

impl Ctx {
    fn q(&mut self, out: bool) -> &mut Queue { if out { &mut self.out } else { &mut self.cap } }

    /// Recompute the CAPTURE format from the visible size.
    fn set_cap_dims(&mut self) {
        let (bpl, size, aw, ah) = self.drv.cap_layout_for(self.cap.fourcc, self.vis_w, self.vis_h);
        self.cap.bpl = bpl;
        self.cap.size = size;
        self.cap.w = aw;
        self.cap.h = ah;
    }

    fn set_out_dims(&mut self, w: u32, h: u32) {
        self.out.w = w;
        self.out.h = h;
        self.out.bpl = 0;
        self.out.size = self.drv.out_size(w, h);
    }

    fn poll(&self) -> u32 {
        let mut rc = 0;
        if self.ev.pending() { rc |= POLLPRI; }
        let src_idle = !self.out.streaming || (self.out.ready.is_empty() && self.out.done.is_empty());
        let dst_idle = !self.cap.streaming || (self.cap.ready.is_empty() && self.cap.done.is_empty() && !self.cap.last_dq);
        if src_idle && dst_idle { return rc | POLLERR; }
        if !self.out.done.is_empty() { rc |= POLLOUT | POLLWRNORM; }
        if !self.cap.done.is_empty() || self.cap.last_dq { rc |= POLLIN | POLLRDNORM; }
        rc
    }

    fn ctrl_val(&self, id: u32) -> Option<Vec<u8>> {
        if let Some((_, v)) = self.cur.iter().find(|(i, _)| *i == id) { return Some(v.clone()); }
        let d = self.drv.ctrls().iter().find(|d| d.id == id)?;
        Some(if d.elem_size != 0 { alloc::vec![0u8; d.elem_size as usize] } else { (d.def as i32).to_le_bytes().to_vec() })
    }
}

// ── port handler ────────────────────────────────────────────────────────────

pub(super) fn handle(dev: u32, msg: &Message) -> Message {
    match msg.tag {
        VFS_OPEN => {
            let open = msg_arg(msg, 4) as u32;
            let Some(Some(drv)) = DRIVERS.lock().get(dev as usize - 1).copied() else { return reply(ENODEV as i64) };
            if let Err(e) = drv.open() { return reply(e as i64); }
            let sd = if drv.streaming() { match drv.open_stream() { Ok(s) => Some(s), Err(e) => return reply(e as i64) } } else { None };
            let mut c = Ctx {
                sd, reconf: None,
                open, dev, drv, out: Queue::new(drv.coded_fourcc()), cap: Queue::new(drv.cap_formats()[0].0), ev: EventQ::new(),
                known: false, vis_w: 640, vis_h: 480, need_cap: false, draining: false, stopped: false,
                pending_last: false, eos_after_last: false, cur: Vec::new(),
            };
            c.set_out_dims(640, 480);
            c.set_cap_dims();
            CTXS.lock().push(c);
            reply(0)
        }
        VFS_CLOSE => {
            let open = msg_arg(msg, 1) as u32;
            let gone = { let mut l = CTXS.lock(); l.iter().position(|c| c.open == open).map(|i| l.remove(i)) };
            if let Some(mut c) = gone {
                c.drv.release(open);
                c.out.free();
                c.cap.free();
                let mut q = REQS.lock();
                for r in q.iter_mut().filter(|r| r.ctx == open) {
                    r.bufs.clear();
                    r.ctx = 0;
                    if r.state == ReqState::Queued { r.state = ReqState::Completed; note_wake(open_key(r.id)); }
                }
            }
            flush_wakes();
            reply(0)
        }
        VFS_POLL => {
            let open = msg_arg(msg, 4) as u32;
            let rc = { let mut l = CTXS.lock(); find(&mut l, open).map_or(POLLERR, |c| c.poll()) };
            poll_reply(rc, open_key(open))
        }
        _ => reply(-38),
    }
}

pub(super) fn mmap_frames(open: u32, off: usize, len: usize) -> Result<Vec<usize>, isize> {
    if off & ((1 << OFF_SHIFT) - 1) != 0 { return Err(EINVAL); }
    let slot = off >> OFF_SHIFT;
    let mut l = CTXS.lock();
    let c = find(&mut l, open).ok_or(ENODEV)?;
    let q = if slot < MAX_BUFS { &c.out } else { &c.cap };
    let b = q.bufs.get(slot % MAX_BUFS).ok_or(EINVAL)?;
    b.mem.pin_frames(len)
}

// ── requests (called from media.rs) ─────────────────────────────────────────

/// MEDIA_REQUEST_IOC_QUEUE: the bound OUTPUT buffers become ready.
pub(super) fn request_queued(ctx: u32, rid: u32, bufs: &[u32]) -> isize {
    let mut l = CTXS.lock();
    let Some(c) = find(&mut l, ctx) else { return ENODEV };
    for &i in bufs {
        if let Some(b) = c.out.bufs.get_mut(i as usize) {
            if b.st == BState::InRequest && b.req == rid { b.st = BState::Queued; c.out.ready.push_back(i); }
        }
    }
    schedule(c);
    0
}

/// Buffers still waiting in a request that went away or was reinitialised.
pub(super) fn request_gone(ctx: u32, bufs: &[u32]) {
    if ctx == 0 { return; }
    let mut l = CTXS.lock();
    if let Some(c) = find(&mut l, ctx) {
        for &i in bufs {
            if let Some(b) = c.out.bufs.get_mut(i as usize) {
                if b.st == BState::InRequest { b.st = BState::Dequeued; b.req = 0; b.flags = 0; }
            }
        }
    }
}

// ── the job engine ──────────────────────────────────────────────────────────

fn request_params(c: &Ctx, rid: u32) -> Option<Vec<u8>> {
    let id = c.drv.params_ctrl();
    if id == 0 { return None; }
    if rid != 0 {
        if let Some(r) = REQS.lock().iter().find(|r| r.id == rid) {
            if let Some((_, v)) = r.ctrls.iter().find(|(i, _)| *i == id) { return Some(v.clone()); }
        }
    }
    c.ctrl_val(id)
}

fn complete_request(rid: u32, idx: u32) {
    if rid == 0 { return; }
    let mut q = REQS.lock();
    if let Some(r) = q.iter_mut().find(|r| r.id == rid) {
        r.bufs.retain(|&i| i != idx);
        if r.bufs.is_empty() { r.state = ReqState::Completed; note_wake(open_key(rid)); }
    }
}

/// A buffer left its request without running: the request forgets it (and
/// completes when it was already queued and nothing else is left).
fn unbind_request(rid: u32, idx: u32, complete: bool) {
    if complete { complete_request(rid, idx); return; }
    if let Some(r) = REQS.lock().iter_mut().find(|r| r.id == rid) { r.bufs.retain(|&i| i != idx); }
}

/// Cancel one queue (STREAMOFF / REQBUFS): buffers go back to the application
/// and requests they were bound to drop them.
fn cancel(c: &mut Ctx, out: bool) {
    let reqs: Vec<(u32, u32, bool)> = c.q(out).bufs.iter().enumerate()
        .filter(|(_, b)| b.req != 0 && (b.st == BState::InRequest || b.st == BState::Queued))
        .map(|(i, b)| (b.req, i as u32, b.st == BState::Queued)).collect();
    c.q(out).stop();
    if let Some(sd) = c.sd.as_mut() {
        if out { sd.reset(false); c.reconf = None; } else { sd.drop_output(); }
    }
    for (r, i, q) in reqs { unbind_request(r, i, q); }
}

fn finish_out(c: &mut Ctx, oi: u32, flags: u32) {
    let seq = c.out.seq;
    c.out.seq = seq.wrapping_add(1);
    let rid = {
        let b = &mut c.out.bufs[oi as usize];
        b.st = BState::Done;
        b.flags = flags;
        b.seq = seq;
        let r = b.req;
        b.req = 0;
        r
    };
    c.out.done.push_back(oi);
    complete_request(rid, oi);
}

fn finish_cap(c: &mut Ctx, ci: u32, used: u32, flags: u32, ts: (u64, u64)) {
    let seq = c.cap.seq;
    c.cap.seq = seq.wrapping_add(1);
    let b = &mut c.cap.bufs[ci as usize];
    b.st = BState::Done;
    b.used = used;
    b.flags = flags;
    b.seq = seq;
    b.ts_sec = ts.0;
    b.ts_usec = ts.1;
    c.cap.done.push_back(ci);
}

/// Mark the end of a run of frames: the newest undequeued CAPTURE buffer gets
/// LAST, or an empty one is returned with LAST. False = none available yet.
fn finish_last(c: &mut Ctx) -> bool {
    if let Some(&i) = c.cap.done.back() {
        c.cap.bufs[i as usize].flags |= BUF_FLAG_LAST;
    } else if let Some(i) = c.cap.ready.pop_front() {
        finish_cap(c, i, 0, BUF_FLAG_LAST, (0, 0));
    } else if c.cap.last_dq {
        // Already at the end of the stream (the last buffer went out empty).
    } else {
        c.pending_last = true;
        return false;
    }
    c.pending_last = false;
    true
}

fn announce(c: &mut Ctx, f: Frame) {
    let initial = !c.known;
    c.vis_w = f.w;
    c.vis_h = f.h;
    c.known = true;
    let before = (c.cap.bpl, c.cap.size, c.cap.w, c.cap.h);
    c.set_cap_dims();
    c.need_cap = true;
    // The first header of a stream: a client that already streams a CAPTURE queue of exactly the
    // announced layout (FFmpeg's hevc_v4l2m2m sets it up from the OUTPUT size before the event can
    // exist, and a header split over several buffers is only seen on a later QBUF) has nothing to
    // redo, so decoding does not wait for an acknowledgement it may never send.
    if initial && c.cap.streaming && before == (c.cap.bpl, c.cap.size, c.cap.w, c.cap.h) { c.need_cap = false; }
    if !initial { finish_last(c); }
    c.ev.send(EVENT_SOURCE_CHANGE, 0, SRC_CH_RESOLUTION);
    note_wake(open_key(c.open));
}

/// Scheduling of a streaming decoder: input is consumed whenever there is room, frames go out
/// in display order into whatever CAPTURE buffers are queued (the two sides are decoupled).
fn schedule_stream(c: &mut Ctx) {
    let Some(mut sd) = c.sd.take() else { return };
    let mut guard = 0;
    loop {
        guard += 1;
        if guard > 4096 { break; }
        // Deliver finished frames.
        if c.cap.streaming && !c.need_cap {
            while sd.pending() > 0 {
                let Some(&ci) = c.cap.ready.front() else { break };
                c.cap.ready.pop_front();
                let (size, bpl, ah) = (c.cap.size, c.cap.bpl, c.cap.h);
                let fit = c.cap.bufs.get(ci as usize).is_some_and(|b| b.mem.capacity() >= size as usize);
                let r = if fit { c.cap.bufs.get(ci as usize).and_then(|b| sd.take(b.mem.bytes(size as usize), bpl, ah)) } else { sd.take(&mut [], 0, 0).map(|(t, _)| (t, true)) };
                let (ts, err) = r.unwrap_or(((0, 0), true));
                finish_cap(c, ci, if err { 0 } else { size }, if err { BUF_FLAG_ERROR } else { 0 }, ts);
                note_wake(open_key(c.open));
            }
        }
        // A source change goes out once everything of the old format has been delivered.
        if let Some((w, h)) = c.reconf {
            if sd.pending() == 0 {
                c.reconf = None;
                announce(c, Frame { w, h, seq: 0 });
            }
            if c.reconf.is_some() { break; }
            continue;
        }
        if c.stopped || c.need_cap { break; }
        if sd.has_backlog() {
            let r = sd.resume();
            if let Some(g) = r.source { c.reconf = Some(g); }
            continue;
        }
        if !c.out.streaming { break; }
        let Some(&oi) = c.out.ready.front() else { break };
        // Backpressure: do not decode further ahead than a few frames while CAPTURE has no room.
        if sd.pending() >= 8 && c.cap.ready.is_empty() { break; }
        let (used, ts, full) = match c.out.bufs.get(oi as usize) {
            Some(b) => (b.used as usize, (b.ts_sec, b.ts_usec), b.used as usize >= b.mem.capacity()),
            None => (0, (0, 0), false),
        };
        let r = match c.out.bufs.get(oi as usize) {
            Some(b) => sd.push(b.mem.bytes(used), ts, full),
            None => StreamPush { source: None, damaged: true },
        };
        c.out.ready.pop_front();
        finish_out(c, oi, if r.damaged { BUF_FLAG_ERROR } else { 0 });
        note_wake(open_key(c.open));
        if let Some(g) = r.source { c.reconf = Some(g); }
    }
    if c.draining && c.out.ready.is_empty() && c.reconf.is_none() && !c.need_cap && !sd.has_backlog() {
        sd.drain();
        // Frames of the drain may still need CAPTURE buffers: deliver, then finish.
        while sd.pending() > 0 {
            let Some(&ci) = c.cap.ready.front() else { break };
            c.cap.ready.pop_front();
            let (size, bpl, ah) = (c.cap.size, c.cap.bpl, c.cap.h);
            let r = c.cap.bufs.get(ci as usize).filter(|b| b.mem.capacity() >= size as usize).and_then(|b| sd.take(b.mem.bytes(size as usize), bpl, ah));
            let (ts, err) = r.unwrap_or(((0, 0), true));
            finish_cap(c, ci, if err { 0 } else { size }, if err { BUF_FLAG_ERROR } else { 0 }, ts);
        }
        if sd.pending() == 0 && finish_last(c) {
            c.draining = false;
            c.stopped = true;
            c.ev.send(EVENT_EOS, 0, 0);
        }
        note_wake(open_key(c.open));
    }
    if c.pending_last && finish_last(c) { note_wake(open_key(c.open)); }
    c.sd = Some(sd);
}

fn schedule(c: &mut Ctx) {
    if c.sd.is_some() { return schedule_stream(c); }
    let stateless = c.drv.stateless();
    if c.out.streaming && !stateless && !c.known {
        if let Some(&oi) = c.out.ready.front() {
            let b = &c.out.bufs[oi as usize];
            match c.drv.parse(b.mem.bytes(b.used as usize), None) {
                Some(f) => announce(c, f),
                None => {
                    c.out.ready.pop_front();
                    finish_out(c, oi, BUF_FLAG_ERROR);
                    note_wake(open_key(c.open));
                }
            }
        }
    }
    loop {
        if c.stopped || c.need_cap || !c.out.streaming || !c.cap.streaming { break; }
        let Some(&oi) = c.out.ready.front() else { break };
        let (rid, ts) = { let b = &c.out.bufs[oi as usize]; (b.req, (b.ts_sec, b.ts_usec)) };
        if stateless && c.drv.hooked() {
            let Some(&ci) = c.cap.ready.front() else { break };
            c.out.ready.pop_front();
            c.cap.ready.pop_front();
            let mut ctrls: Vec<(u32, Vec<u8>)> = if rid != 0 {
                REQS.lock().iter().find(|r| r.id == rid).map(|r| r.ctrls.clone()).unwrap_or_default()
            } else { Vec::new() };
            for (i, v) in c.cur.iter() { if !ctrls.iter().any(|(x, _)| x == i) { ctrls.push((*i, v.clone())); } }
            let cap_ts: Vec<u64> = c.cap.bufs.iter().map(|b| b.ts_sec.wrapping_mul(1_000_000_000).wrapping_add(b.ts_usec.wrapping_mul(1000))).collect();
            let drv = c.drv;
            let (fourcc, bpl, size, w, h, open) = (c.cap.fourcc, c.cap.bpl, c.cap.size, c.vis_w, c.vis_h, c.open);
            let ok = c.cap.bufs[ci as usize].mem.capacity() >= size as usize && {
                let b = &c.out.bufs[oi as usize];
                let src = b.mem.bytes(b.used as usize);
                let dst = c.cap.bufs[ci as usize].mem.bytes(size as usize);
                drv.decode(&mut DecodeJob { open, src, ctrls: &ctrls, cap_idx: ci as usize, cap_ts: &cap_ts, dst, fourcc, bpl, w, h })
            };
            finish_cap(c, ci, if ok { size } else { 0 }, if ok { 0 } else { BUF_FLAG_ERROR }, ts);
            finish_out(c, oi, if ok { 0 } else { BUF_FLAG_ERROR });
            note_wake(open_key(c.open));
            continue;
        }
        let params = if stateless { request_params(c, rid) } else { None };
        let parsed = { let b = &c.out.bufs[oi as usize]; c.drv.parse(b.mem.bytes(b.used as usize), params.as_deref()) };
        let Some(f) = parsed else {
            c.out.ready.pop_front();
            finish_out(c, oi, BUF_FLAG_ERROR);
            note_wake(open_key(c.open));
            continue;
        };
        if !stateless && (f.w != c.vis_w || f.h != c.vis_h) {
            announce(c, f);
            break;
        }
        let Some(&ci) = c.cap.ready.front() else { break };
        c.out.ready.pop_front();
        c.cap.ready.pop_front();
        let (bpl, size, ah) = (c.cap.bpl, c.cap.size, c.cap.h);
        let ok = f.w <= c.cap.w && f.h <= ah && c.cap.bufs[ci as usize].mem.capacity() >= size as usize;
        if ok {
            let dst = c.cap.bufs[ci as usize].mem.bytes(size as usize);
            c.drv.render(&f, dst, bpl, ah);
            finish_cap(c, ci, size, 0, ts);
        } else {
            finish_cap(c, ci, 0, BUF_FLAG_ERROR, ts);
        }
        finish_out(c, oi, if ok { 0 } else { BUF_FLAG_ERROR });
        note_wake(open_key(c.open));
    }
    if c.pending_last && finish_last(c) { note_wake(open_key(c.open)); }
    if c.draining && c.out.ready.is_empty() && !c.need_cap && finish_last(c) {
        c.draining = false;
        c.stopped = true;
        c.ev.send(EVENT_EOS, 0, 0);
        note_wake(open_key(c.open));
    }
}

// ── ioctls ──────────────────────────────────────────────────────────────────

fn fmt_write(b: &mut [u8], q: &Queue, cap: bool) {
    for x in &mut b[8..] { *x = 0; }
    let cs = if cap { 3 } else { 0 };
    p32(b, 8, q.w);
    p32(b, 12, q.h);
    p32(b, 16, q.fourcc);
    p32(b, 20, FIELD_NONE);
    if q.mp {
        p32(b, 24, cs);
        p32(b, 28, q.size);
        p32(b, 32, q.bpl);
        b[188] = 1;
    } else {
        p32(b, 24, q.bpl);
        p32(b, 28, q.size);
        p32(b, 32, cs);
    }
}

/// Offsets of (width, height, fourcc) in a v4l2_format for the type.
fn fmt_read(b: &[u8], mp: bool) -> (u32, u32, u32, u32) {
    let _ = mp;
    (g32(b, 8), g32(b, 12), g32(b, 16), if mp { g32(b, 28) } else { g32(b, 28) })
}

/// Reset the dimensions/decoder state for a new OUTPUT format.
fn set_out_fmt(c: &mut Ctx, w: u32, h: u32) {
    if let Some(sd) = c.sd.as_mut() { sd.reset(true); c.reconf = None; }
    c.set_out_dims(w, h);
    c.vis_w = w;
    c.vis_h = h;
    c.known = c.drv.stateless();
    c.need_cap = false;
    c.set_cap_dims();
}

fn buf_caps(c: &Ctx, out: bool) -> u32 {
    BUF_CAP_MMAP | BUF_CAP_ORPHANED | if out && c.drv.stateless() { BUF_CAP_REQUESTS } else { 0 }
}

/// Fill a `struct v4l2_buffer` (and the plane array when `mp`).
fn buf_fill(b: &mut [u8; 88], q: &Queue, idx: usize, out: bool, mp: bool, user_planes: usize) -> isize {
    let bf = &q.bufs[idx];
    let mut flags = bf.flags | BUF_FLAG_TIMESTAMP_COPY;
    match bf.st {
        BState::Queued => flags |= BUF_FLAG_QUEUED,
        BState::Done => flags |= BUF_FLAG_DONE,
        BState::InRequest => flags |= BUF_FLAG_IN_REQUEST,
        BState::Dequeued => {}
    }
    let off = ((if out { 0 } else { MAX_BUFS } + idx) << OFF_SHIFT) as u32;
    p32(b, 0, idx as u32);
    p32(b, 12, flags);
    p32(b, 16, FIELD_NONE);
    p64(b, 24, bf.ts_sec);
    p64(b, 32, bf.ts_usec);
    p32(b, 56, bf.seq);
    p32(b, 60, MEMORY_MMAP);
    if mp {
        p32(b, 8, 0);
        p32(b, 72, 1);
        let mut pl = [0u8; 64];
        p32(&mut pl, 0, bf.used);
        p32(&mut pl, 4, q.size);
        p32(&mut pl, 8, off);
        let r = wr(user_planes, &pl);
        if r != 0 { return r; }
    } else {
        p32(b, 8, bf.used);
        p32(b, 64, off);
        p32(b, 72, q.size);
    }
    0
}

fn queue_checks(c: &Ctx, b: &[u8; 88]) -> Result<(bool, bool, usize), isize> {
    let (out, mp) = which(g32(b, 4)).ok_or(EINVAL)?;
    let q = if out { &c.out } else { &c.cap };
    if q.mp != mp && !q.bufs.is_empty() { return Err(EINVAL); }
    let idx = g32(b, 0) as usize;
    if idx >= q.bufs.len() { return Err(EINVAL); }
    Ok((out, mp, idx))
}

pub(super) fn ioctl(pid: u32, fd: usize, dev: u32, open: u32, cmd: usize, arg: usize) -> isize {
    match cmd {
        VIDIOC_DQBUF => return dqbuf(fd, pid, open, arg),
        VIDIOC_DQEVENT => return dqevent(fd, pid, open, arg),
        VIDIOC_EXPBUF => return expbuf(pid, open, arg),
        _ => {}
    }
    let r = {
        let mut l = CTXS.lock();
        let Some(c) = find(&mut l, open) else { return ENODEV };
        locked(c, pid, dev, cmd, arg)
    };
    r
}

fn locked(c: &mut Ctx, pid: u32, dev: u32, cmd: usize, arg: usize) -> isize {
    let _ = dev;
    match cmd {
        VIDIOC_QUERYCAP => {
            let mut b = [0u8; 104];
            pstr(&mut b, 0, 16, c.drv.driver());
            pstr(&mut b, 16, 32, c.drv.card());
            pstr(&mut b, 48, 32, c.drv.bus());
            p32(&mut b, 80, (6 << 16) | (12 << 8));
            p32(&mut b, 84, CAP_M2M_MPLANE | CAP_STREAMING | CAP_DEVICE_CAPS);
            p32(&mut b, 88, CAP_M2M_MPLANE | CAP_STREAMING);
            wr(arg, &b)
        }
        VIDIOC_ENUM_FMT => {
            let mut b = match rd::<64>(arg) { Ok(b) => b, Err(e) => return e };
            let Some((out, _)) = which(g32(&b, 4)) else { return EINVAL };
            let idx = g32(&b, 0) as usize;
            if idx != 0 && out { return EINVAL; }
            let Some(&(cap_fc, cap_desc)) = c.drv.cap_formats().get(idx) else { return EINVAL };
            for x in &mut b[8..] { *x = 0; }
            if out {
                p32(&mut b, 8, if c.drv.stateless() { 1 } else { 1 | 8 }); // COMPRESSED [| DYN_RESOLUTION]
                pstr(&mut b, 12, 32, c.drv.coded_desc());
                p32(&mut b, 44, c.drv.coded_fourcc());
            } else {
                pstr(&mut b, 12, 32, cap_desc);
                p32(&mut b, 44, cap_fc);
            }
            wr(arg, &b)
        }
        VIDIOC_ENUM_FRAMESIZES => {
            let mut b = match rd::<44>(arg) { Ok(b) => b, Err(e) => return e };
            let pf = g32(&b, 4);
            if g32(&b, 0) != 0 || (pf != c.drv.coded_fourcc() && !c.drv.cap_formats().iter().any(|f| f.0 == pf)) { return EINVAL; }
            for x in &mut b[8..] { *x = 0; }
            p32(&mut b, 8, 3); // STEPWISE
            for (o, v) in [(12, 16u32), (16, MAX_DIM), (20, 1), (24, 16), (28, MAX_DIM), (32, 1)] { p32(&mut b, o, v); }
            wr(arg, &b)
        }
        VIDIOC_G_FMT | VIDIOC_S_FMT | VIDIOC_TRY_FMT => {
            let mut b = match rd::<208>(arg) { Ok(b) => b, Err(e) => return e };
            let Some((out, mp)) = which(g32(&b, 0)) else { return EINVAL };
            if cmd == VIDIOC_G_FMT {
                c.q(out).mp = mp;
                fmt_write(&mut b, c.q(out), !out);
                return wr(arg, &b);
            }
            let (w, h, _fc, _) = fmt_read(&b, mp);
            if cmd == VIDIOC_S_FMT && c.q(out).busy_bufs() { return EBUSY; }
            if cmd == VIDIOC_S_FMT && !c.q(out).bufs.is_empty() { return EBUSY; }
            // The result is what the device would accept; TRY leaves the context alone.
            let mut t = Queue::new(0);
            t.mp = mp;
            if out {
                let (w, h) = (clamp_dim(w), clamp_dim(h));
                t.fourcc = c.drv.coded_fourcc();
                t.w = w; t.h = h; t.bpl = 0; t.size = c.drv.out_size(w, h);
                if cmd == VIDIOC_S_FMT { c.out.mp = mp; set_out_fmt(c, w, h); }
            } else {
                let fcc = c.drv.cap_formats().iter().map(|f| f.0).find(|&f| f == _fc).unwrap_or(c.cap.fourcc);
                let (bpl, size, aw, ah) = c.drv.cap_layout_for(fcc, c.vis_w, c.vis_h);
                t.fourcc = fcc;
                t.w = aw; t.h = ah; t.bpl = bpl; t.size = size;
                if cmd == VIDIOC_S_FMT { c.cap.mp = mp; c.cap.fourcc = fcc; c.set_cap_dims(); }
            }
            fmt_write(&mut b, &t, !out);
            wr(arg, &b)
        }
        VIDIOC_REQBUFS | VIDIOC_CREATE_BUFS => {
            let create = cmd == VIDIOC_CREATE_BUFS;
            let mut b = match rd::<256>(arg) { Ok(b) => b, Err(e) => return e };
            let (cnt_o, ty_o, mem_o) = if create { (4, 16, 8) } else { (0, 4, 8) };
            let Some((out, mp)) = which(g32(&b, ty_o)) else { return EINVAL };
            if g32(&b, mem_o) != MEMORY_MMAP { return EINVAL; }
            let count = g32(&b, cnt_o) as usize;
            let caps = buf_caps(c, out);
            let first;
            if !create {
                cancel(c, out);
                c.q(out).free();
                if !out { c.drv.release(c.open); }
                c.q(out).mp = mp;
                if out { c.draining = false; c.stopped = false; }
                first = 0;
            } else {
                if c.q(out).mp != mp && !c.q(out).bufs.is_empty() { return EINVAL; }
                if g32(&b, 44) < c.q(out).size && g32(&b, 44) != 0 { return EINVAL; }
                first = c.q(out).bufs.len();
            }
            let n = count.min(MAX_BUFS - first);
            let size = c.q(out).size as usize;
            let mut got = 0;
            for _ in 0..n {
                match Mem::alloc(size) {
                    Ok(mem) => {
                        c.q(out).bufs.push(Buf { mem, st: BState::Dequeued, used: 0, flags: 0, seq: 0, ts_sec: 0, ts_usec: 0, req: 0 });
                        got += 1;
                    }
                    Err(e) => {
                        if got == 0 && !create { return e; }
                        break;
                    }
                }
            }
            if create { p32(&mut b, 0, first as u32); }
            p32(&mut b, cnt_o, got as u32);
            p32(&mut b, if create { 224 } else { 12 }, caps);
            wr(arg, &b)
        }
        VIDIOC_QUERYBUF | VIDIOC_QBUF | VIDIOC_PREPARE_BUF => qbuf_like(c, pid, cmd, arg),
        VIDIOC_STREAMON | VIDIOC_STREAMOFF => {
            let b = match rd::<4>(arg) { Ok(b) => b, Err(e) => return e };
            let Some((out, mp)) = which(g32(&b, 0)) else { return EINVAL };
            if c.q(out).mp != mp && !c.q(out).bufs.is_empty() { return EINVAL; }
            if cmd == VIDIOC_STREAMON {
                if c.q(out).bufs.is_empty() { return EINVAL; }
                c.q(out).streaming = true;
                // STREAMON on a CAPTURE queue that already streams is the client's acknowledgement of a
                // source change too: FFmpeg's hevc_v4l2m2m starts CAPTURE before the first header is
                // seen and re-runs REQBUFS/STREAMON on it afterwards without a STREAMOFF.
                if !out { c.need_cap = false; }
                schedule(c);
            } else {
                cancel(c, out);
                c.draining = false;
                c.stopped = false;
                c.pending_last = false;
                if out { c.q(false).last_dq = false; }
            }
            0
        }
        VIDIOC_DECODER_CMD | VIDIOC_TRY_DECODER_CMD => {
            if c.drv.stateless() { return ENOTTY; }
            let b = match rd::<72>(arg) { Ok(b) => b, Err(e) => return e };
            let (cm, fl) = (g32(&b, 0), g32(&b, 4));
            if cm > 1 || fl != 0 { return EINVAL; }
            if cmd == VIDIOC_TRY_DECODER_CMD { return 0; }
            if cm == 1 {
                if !c.out.streaming || !c.cap.streaming || c.draining || c.stopped { return 0; }
                c.draining = true;
            } else {
                c.stopped = false;
                c.draining = false;
                c.pending_last = false;
                c.cap.last_dq = false;
            }
            schedule(c);
            0
        }
        VIDIOC_SUBSCRIBE_EVENT | VIDIOC_UNSUBSCRIBE_EVENT => {
            let b = match rd::<32>(arg) { Ok(b) => b, Err(e) => return e };
            if cmd == VIDIOC_UNSUBSCRIBE_EVENT { return c.ev.unsubscribe(&b); }
            let stateful = !c.drv.stateless();
            c.ev.subscribe(&b, |t| stateful && (t == EVENT_EOS || t == EVENT_SOURCE_CHANGE))
        }
        VIDIOC_G_SELECTION | VIDIOC_G_CROP => {
            let sel = cmd == VIDIOC_G_SELECTION;
            let mut b = [0u8; 64];
            match rd_vec(arg, if sel { 64 } else { 20 }) { Ok(v) => b[..v.len()].copy_from_slice(&v), Err(e) => return e }
            let Some((out, _)) = which(g32(&b, 0)) else { return EINVAL };
            if out { return EINVAL; }
            let (l, t, w, h);
            if sel {
                match g32(&b, 4) {
                    0x100 | 0x101 => { l = 0; t = 0; w = c.vis_w; h = c.vis_h; }
                    0x102 | 0x103 => { l = 0; t = 0; w = c.cap.w; h = c.cap.h; }
                    _ => return EINVAL,
                }
                for (o, v) in [(12, l), (16, t), (20, w), (24, h)] { p32(&mut b, o, v); }
            } else {
                for (o, v) in [(4, 0u32), (8, 0), (12, c.vis_w), (16, c.vis_h)] { p32(&mut b, o, v); }
            }
            wr(arg, &b[..if sel { 64 } else { 20 }])
        }
        VIDIOC_QUERYCTRL | VIDIOC_QUERY_EXT_CTRL => {
            let ext = cmd == VIDIOC_QUERY_EXT_CTRL;
            let mut b = if ext { match rd::<232>(arg) { Ok(b) => b.to_vec(), Err(e) => return e } }
                        else { match rd::<68>(arg) { Ok(b) => b.to_vec(), Err(e) => return e } };
            let raw = g32(&b, 0);
            let next = raw & (CTRL_FLAG_NEXT_CTRL | CTRL_FLAG_NEXT_COMPOUND);
            let id = raw & !(CTRL_FLAG_NEXT_CTRL | CTRL_FLAG_NEXT_COMPOUND);
            let defs = c.drv.ctrls();
            let d = if next != 0 {
                defs.iter().filter(|d| d.id > id && (d.elem_size == 0 || next & CTRL_FLAG_NEXT_COMPOUND != 0))
                    .min_by_key(|d| d.id)
            } else { defs.iter().find(|d| d.id == id) };
            let Some(d) = d else { return EINVAL };
            if !ext && d.elem_size != 0 { return EINVAL; }
            for x in &mut b[4..] { *x = 0; }
            p32(&mut b, 0, d.id);
            p32(&mut b, 4, d.ty);
            pstr(&mut b, 8, 32, d.name);
            if ext {
                let dynamic = d.elem_size != 0 && d.flags & CTRL_FLAG_DYNAMIC_ARRAY != 0;
                // As Linux: min/max/step/def are the element range of integer arrays (0 for structs);
                // elems is the current element count, dims[0] the capacity of a dynamic array.
                let (emin, emax, estep) = if d.elem_size == 0 { (d.min as u64, d.max as u64, d.step) } else {
                    match d.ty { 0x100 => (0, 0xff, 1), 0x101 => (0, 0xffff, 1), 0x102 => (0, 0xffff_ffff, 1), _ => (0, 0, 0) }
                };
                p64(&mut b, 40, emin);
                p64(&mut b, 48, emax);
                p64(&mut b, 56, estep);
                p64(&mut b, 64, if d.elem_size == 0 { d.def as u64 } else { 0 });
                p32(&mut b, 72, d.flags | if d.elem_size != 0 { CTRL_FLAG_HAS_PAYLOAD } else { 0 });
                p32(&mut b, 76, d.elem_size.max(4));
                let elems = if dynamic {
                    c.ctrl_val(d.id).map_or(1, |v| (v.len() / d.elem_size as usize) as u32)
                } else { 1 };
                p32(&mut b, 80, elems);
                p32(&mut b, 84, if dynamic { 1 } else { 0 });
                if dynamic { p32(&mut b, 88, d.max as u32); }
            } else {
                p32(&mut b, 40, d.min as u32);
                p32(&mut b, 44, d.max as u32);
                p32(&mut b, 48, d.step as u32);
                p32(&mut b, 52, d.def as u32);
                p32(&mut b, 56, d.flags);
            }
            wr(arg, &b)
        }
        VIDIOC_G_CTRL | VIDIOC_S_CTRL => {
            let mut b = match rd::<8>(arg) { Ok(b) => b, Err(e) => return e };
            let id = g32(&b, 0);
            let Some(d) = c.drv.ctrls().iter().find(|d| d.id == id && d.elem_size == 0) else { return EINVAL };
            if cmd == VIDIOC_S_CTRL {
                if d.flags & 0x4 != 0 { return EACCES; }
                let v = g32(&b, 4) as i32 as i64;
                if v < d.min || v > d.max { return ERANGE; }
                c.cur.retain(|(i, _)| *i != id);
                c.cur.push((id, (v as i32).to_le_bytes().to_vec()));
            } else {
                let v = c.ctrl_val(id).unwrap_or_default();
                p32(&mut b, 4, g32(&v, 0));
            }
            wr(arg, &b)
        }
        VIDIOC_G_EXT_CTRLS | VIDIOC_S_EXT_CTRLS | VIDIOC_TRY_EXT_CTRLS => ext_ctrls(c, pid, cmd, arg),
        _ => ENOTTY,
    }
}

fn qbuf_like(c: &mut Ctx, pid: u32, cmd: usize, arg: usize) -> isize {
    let mut b = match rd::<88>(arg) { Ok(b) => b, Err(e) => return e };
    let (out, mp, idx) = match queue_checks(c, &b) { Ok(v) => v, Err(e) => return e };
    let planes = g64(&b, 64) as usize;
    if mp && (planes == 0 || g32(&b, 72) < 1) { return EINVAL; }
    if cmd != VIDIOC_QUERYBUF {
        if g32(&b, 60) != MEMORY_MMAP { return EINVAL; }
        if c.q(out).bufs[idx].st != BState::Dequeued { return EINVAL; }
        let stateless = c.drv.stateless();
        let want_req = g32(&b, 12) & BUF_FLAG_REQUEST_FD != 0;
        if out && stateless && !want_req && cmd == VIDIOC_QBUF { return EBADR; }
        if want_req && !(out && stateless) { return EBADR; }
        // Input of an OUTPUT buffer: payload size and timestamp.
        let size = c.q(out).size;
        let (used, ts_s, ts_u) = if out {
            let u = if mp {
                match rd::<64>(planes) { Ok(p) => g32(&p, 0), Err(e) => return e }
            } else { g32(&b, 8) };
            (if u == 0 { size } else { u }, g64(&b, 24), g64(&b, 32))
        } else { (0, 0, 0) };
        if used > size { return EINVAL; }
        if cmd == VIDIOC_PREPARE_BUF { return 0; }
        if out {
            let bf = &mut c.out.bufs[idx];
            bf.used = used;
            bf.ts_sec = ts_s;
            bf.ts_usec = ts_u;
        }
        if want_req {
            let Some(rid) = request_of_fd(pid, g32(&b, 80) as i32) else { return EINVAL };
            let mut q = REQS.lock();
            let Some(r) = q.iter_mut().find(|r| r.id == rid) else { return EINVAL };
            if r.state != ReqState::Idle { return EBUSY; }
            if r.ctx != 0 && r.ctx != c.open { return EINVAL; }
            r.ctx = c.open;
            r.bufs.push(idx as u32);
            drop(q);
            let bf = &mut c.out.bufs[idx];
            bf.st = BState::InRequest;
            bf.req = rid;
        } else {
            let q = c.q(out);
            q.bufs[idx].st = BState::Queued;
            q.ready.push_back(idx as u32);
            schedule(c);
        }
    }
    let q = if out { &c.out } else { &c.cap };
    let r = buf_fill(&mut b, q, idx, out, mp, planes);
    if r != 0 { return r; }
    wr(arg, &b)
}

fn ext_ctrls(c: &mut Ctx, pid: u32, cmd: usize, arg: usize) -> isize {
    let mut h = match rd::<32>(arg) { Ok(b) => b, Err(e) => return e };
    let (which_, count, req_fd, ptr) = (g32(&h, 0), g32(&h, 4) as usize, g32(&h, 12) as i32, g64(&h, 24) as usize);
    if count == 0 { return 0; }
    if count > 64 { return EINVAL; }
    let mut arr = match rd_vec(ptr, count * 20) { Ok(v) => v, Err(e) => return e };
    let set = cmd == VIDIOC_S_EXT_CTRLS;
    let try_ = cmd == VIDIOC_TRY_EXT_CTRLS;
    let get = cmd == VIDIOC_G_EXT_CTRLS;
    let rid = if which_ == WHICH_REQUEST_VAL {
        match request_of_fd(pid, req_fd) { Some(r) => r, None => return EINVAL }
    } else { 0 };
    if rid != 0 {
        let q = REQS.lock();
        let Some(r) = q.iter().find(|r| r.id == rid) else { return EINVAL };
        if get && r.state != ReqState::Completed { return EACCES; }
        if set && r.state != ReqState::Idle { return EBUSY; }
    }
    let defs = c.drv.ctrls();
    let mut updates: Vec<(u32, Vec<u8>)> = Vec::new();
    for i in 0..count {
        let o = i * 20;
        let (id, size, up) = (g32(&arr, o), g32(&arr, o + 4), g64(&arr, o + 12) as usize);
        let fail = |h: &mut [u8; 32], e: isize| { p32(h, 8, i as u32); let _ = wr(arg, &h[..]); e };
        let Some(d) = defs.iter().find(|d| d.id == id) else { return fail(&mut h, EINVAL) };
        if d.elem_size != 0 {
            let dynamic = d.flags & CTRL_FLAG_DYNAMIC_ARRAY != 0;
            if get {
                let v = if rid != 0 { REQS.lock().iter().find(|r| r.id == rid).and_then(|r| r.ctrls.iter().find(|(x, _)| *x == id).map(|(_, v)| v.clone())) } else { None }
                    .or_else(|| c.ctrl_val(id)).unwrap_or_default();
                if size < v.len() as u32 || (!dynamic && size < d.elem_size) {
                    p32(&mut arr, o + 4, (v.len() as u32).max(d.elem_size * (!dynamic) as u32));
                    let _ = wr(ptr, &arr);
                    return fail(&mut h, ENOSPC);
                }
                if dynamic { p32(&mut arr, o + 4, v.len() as u32); }
                let r = wr(up, &v);
                if r != 0 { return r; }
            } else {
                let n = if dynamic { size } else { d.elem_size };
                if dynamic {
                    if size % d.elem_size != 0 || size / d.elem_size > d.max as u32 { return fail(&mut h, ERANGE); }
                } else if size < d.elem_size { p32(&mut arr, o + 4, d.elem_size); let _ = wr(ptr, &arr); return fail(&mut h, ENOSPC); }
                let v = match rd_vec(up, n as usize) { Ok(v) => v, Err(e) => return e };
                if d.flags & 0x4 != 0 && set { return fail(&mut h, EACCES); }
                updates.push((id, v));
            }
        } else {
            let val = g32(&arr, o + 12) as i32 as i64;
            if get {
                let v = c.ctrl_val(id).unwrap_or_default();
                p32(&mut arr, o + 12, g32(&v, 0));
            } else {
                if d.flags & 0x4 != 0 && set { return fail(&mut h, EACCES); }
                if val < d.min || val > d.max { return fail(&mut h, ERANGE); }
                updates.push((id, (val as i32).to_le_bytes().to_vec()));
            }
        }
    }
    if set {
        if rid != 0 {
            let mut q = REQS.lock();
            if let Some(r) = q.iter_mut().find(|r| r.id == rid) {
                for (id, v) in updates { r.ctrls.retain(|(i, _)| *i != id); r.ctrls.push((id, v)); }
            }
        } else {
            for (id, v) in updates { c.cur.retain(|(i, _)| *i != id); c.cur.push((id, v)); }
        }
    }
    let _ = try_;
    let _ = WHICH_DEF_VAL;
    if get { let r = wr(ptr, &arr); if r != 0 { return r; } }
    0
}

fn expbuf(pid: u32, open: u32, arg: usize) -> isize {
    let mut b = match rd::<64>(arg) { Ok(b) => b, Err(e) => return e };
    let Some((out, _)) = which(g32(&b, 0)) else { return EINVAL };
    let idx = g32(&b, 4) as usize;
    if g32(&b, 8) != 0 { return EINVAL; }
    let handle = {
        let mut l = CTXS.lock();
        let Some(c) = find(&mut l, open) else { return ENODEV };
        let Some(bf) = c.q(out).bufs.get(idx) else { return EINVAL };
        bf.mem.handle
    };
    match mem::export_fd(pid, handle, g32(&b, 12) & 0x8_0000 != 0) {
        Ok(fd) => { p32(&mut b, 16, fd as u32); wr(arg, &b) }
        Err(e) => e,
    }
}

fn dqbuf(fd: usize, pid: u32, open: u32, arg: usize) -> isize {
    let mut b = match rd::<88>(arg) { Ok(b) => b, Err(e) => return e };
    let Some((out, mp)) = which(g32(&b, 4)) else { return EINVAL };
    let planes = g64(&b, 64) as usize;
    if mp && planes == 0 { return EINVAL; }
    let nonblock = vfs::fd_nonblock(pid, fd);
    let deadline = monotonic_ns() + 3_000_000_000;
    loop {
        {
            let mut l = CTXS.lock();
            let Some(c) = find(&mut l, open) else { return ENODEV };
            let q = c.q(out);
            if let Some(i) = q.done.pop_front() {
                let i = i as usize;
                if q.bufs[i].flags & BUF_FLAG_LAST != 0 { q.last_dq = true; }
                q.bufs[i].st = BState::Dequeued;
                let r = buf_fill(&mut b, q, i, out, mp, planes);
                q.bufs[i].flags = 0;
                drop(l);
                if r != 0 { return r; }
                return wr(arg, &b);
            }
            if !out && q.last_dq { return EPIPE; }
            if !q.streaming { return EINVAL; }
            if nonblock { return EAGAIN; }
        }
        if monotonic_ns() > deadline { return EAGAIN; }
        if sleep_until_ns(deadline_after_ns(1_000_000), 0, true) < 0 { return EINTR; }
    }
}

fn dqevent(fd: usize, pid: u32, open: u32, arg: usize) -> isize {
    let nonblock = vfs::fd_nonblock(pid, fd);
    let deadline = monotonic_ns() + 3_000_000_000;
    loop {
        {
            let mut l = CTXS.lock();
            let Some(c) = find(&mut l, open) else { return ENODEV };
            if let Some(e) = c.ev.pop() { drop(l); return wr(arg, &e); }
        }
        if nonblock || monotonic_ns() > deadline { return ENOENT; }
        if sleep_until_ns(deadline_after_ns(1_000_000), 0, true) < 0 { return EINTR; }
    }
}
