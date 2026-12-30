//! `vdec-test`: a virtual decoder on the m2m framework, visible in QEMU on
//! both arches (off by default, like Linux vicodec/visl; `vdec.test=1` on the kernel command line creates the nodes). Two
//! nodes share one "codec": a stateful decoder /dev/video10 (OUTPUT `VDT1`)
//! and a stateless request-API decoder /dev/video11 (OUTPUT `VDTS`) behind
//! /dev/media0. Its "bitstream" is a 16-byte header plus any payload:
//!
//!   VDT1  magic "VDT1", u16 width, u16 height, u32 sequence, u32 reserved
//!   VDTS  magic "VDTS" + payload; width/height/sequence come from the
//!         per-request control VDEC_PARAMS {u32 w, h, seq, reserved}
//!
//! and a frame decodes deterministically into NV12 (see `render`), so a test
//! recomputes every pixel. Dimensions are 16-aligned in CAPTURE, with the
//! visible rectangle reported as the COMPOSE selection.

use super::m2m::{self, CtrlDef, Frame, M2mDriver, MenuItem, StreamDec, StreamPush, FOURCC_NV12, FOURCC_NV12M};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use super::*;

pub(crate) const CID_MIN_BUFFERS_FOR_CAPTURE: u32 = 0x0098_0927;
pub(crate) const CID_VDEC_PARAMS: u32 = 0x00A4_0FF0;
/// A dynamic U32 array (max 64 elements), for the dynamic-array control tests.
pub(crate) const CID_VDEC_DYN: u32 = 0x00A4_0FF1;

/// A menu control and an integer-menu control of the async node, for VIDIOC_QUERYMENU.
pub(crate) const CID_VDEC_MODE: u32 = 0x00A4_0FF2;
pub(crate) const CID_VDEC_RATE: u32 = 0x00A4_0FF3;

// No MIN_BUFFERS_FOR_CAPTURE: the fake VDT1 coded format is no codec v4l2-compliance knows, so it
// (rightly) expects that control only on real stateful decoders.
static CTRLS_ASYNC: [CtrlDef; 2] = [
    CtrlDef { id: CID_VDEC_MODE, ty: 3, name: "vdec-test Mode", min: 0, max: 2, step: 1, def: 1, flags: 0, elem_size: 0 },
    CtrlDef { id: CID_VDEC_RATE, ty: 9, name: "vdec-test Rate", min: 0, max: 2, step: 1, def: 0, flags: 0, elem_size: 0 },
];
const MODES: [&str; 3] = ["Off", "Fast", "Slow"];
const RATES: [i64; 3] = [100, 250, 4000];

static CTRLS_STATEFUL: [CtrlDef; 1] = [
    CtrlDef { id: CID_MIN_BUFFERS_FOR_CAPTURE, ty: 1, name: "Minimum Number of Capture Buffers",
              min: 1, max: 32, step: 1, def: 2, flags: 0x4, elem_size: 0 },
];
static CTRLS_STATELESS: [CtrlDef; 2] = [
    CtrlDef { id: CID_VDEC_PARAMS, ty: 0x100, name: "vdec-test Frame Parameters",
              min: 0, max: 255, step: 1, def: 0, flags: 0, elem_size: 16 },
    CtrlDef { id: CID_VDEC_DYN, ty: 0x102, name: "vdec-test Dynamic Array",
              min: 0, max: 64, step: 1, def: 0, flags: 0x800, elem_size: 4 },
];

/// NV12 in one memory plane, then in two (Y and CbCr, each its own buffer).
static CAP_FORMATS: [(u32, &str); 2] = [(FOURCC_NV12, "Y/UV 4:2:0"), (FOURCC_NV12M, "Y/UV 4:2:0 (N-C)")];

struct Vdec { stateless: bool }

static STATEFUL: Vdec = Vdec { stateless: false };
static STATELESS: Vdec = Vdec { stateless: true };

fn align16(v: u32) -> u32 { (v + 15) & !15 }

impl M2mDriver for Vdec {
    fn driver(&self) -> &'static str { "vdec-test" }
    fn card(&self) -> &'static str { if self.stateless { "vdec-test stateless decoder" } else { "vdec-test stateful decoder" } }
    fn stateless(&self) -> bool { self.stateless }
    fn coded_fourcc(&self) -> u32 { u32::from_le_bytes(if self.stateless { *b"VDTS" } else { *b"VDT1" }) }
    fn coded_desc(&self) -> &'static str { if self.stateless { "vdec-test slice" } else { "vdec-test stream" } }
    fn ctrls(&self) -> &'static [CtrlDef] { if self.stateless { &CTRLS_STATELESS } else { &CTRLS_STATEFUL } }
    fn out_size(&self, _w: u32, _h: u32) -> u32 { 1 << 16 }
    fn cap_layout(&self, w: u32, h: u32) -> (u32, u32, u32, u32) {
        let (aw, ah) = (align16(w), align16(h));
        (aw, aw * ah * 3 / 2, aw, ah)
    }
    fn params_ctrl(&self) -> u32 { if self.stateless { CID_VDEC_PARAMS } else { 0 } }
    fn cap_formats(&self) -> &'static [(u32, &'static str)] { &CAP_FORMATS }

    fn parse(&self, src: &[u8], params: Option<&[u8]>) -> Option<Frame> {
        let ok = |w: u32, h: u32| (16..=4096).contains(&w) && (16..=4096).contains(&h);
        if self.stateless {
            if src.len() < 4 || &src[0..4] != b"VDTS" { return None; }
            let p = params?;
            if p.len() < 12 { return None; }
            let (w, h, seq) = (g32(p, 0), g32(p, 4), g32(p, 8));
            return if ok(w, h) { Some(Frame { w, h, seq }) } else { None };
        }
        if src.len() < 16 || &src[0..4] != b"VDT1" { return None; }
        let w = u16::from_le_bytes([src[4], src[5]]) as u32;
        let h = u16::from_le_bytes([src[6], src[7]]) as u32;
        if !ok(w, h) { return None; }
        Some(Frame { w, h, seq: g32(src, 8) })
    }

    fn render(&self, f: &Frame, dst: &mut [u8], bpl: u32, coded_h: u32) {
        let (bpl, ah) = (bpl as usize, coded_h as usize);
        let s = f.seq;
        for y in 0..ah {
            for x in 0..bpl {
                dst[y * bpl + x] = (x as u32).wrapping_add(2u32.wrapping_mul(y as u32)).wrapping_add(3u32.wrapping_mul(s)) as u8;
            }
        }
        let uv = bpl * ah;
        for cy in 0..ah / 2 {
            for cx in 0..bpl / 2 {
                let o = uv + cy * bpl + 2 * cx;
                dst[o] = (3u32.wrapping_mul(cx as u32)).wrapping_add(cy as u32).wrapping_add(s) as u8;
                dst[o + 1] = (cx as u32).wrapping_add(5u32.wrapping_mul(cy as u32)).wrapping_add(2u32.wrapping_mul(s)) as u8;
            }
        }
    }
}

/// /dev/video12: the VDT1 stream through the STREAMING decoder hook (`m2m::schedule_stream`), the path real
/// hardware decoders use. Output is decoupled from input: a frame comes out only when the next one arrives
/// (one frame of reorder delay) or on drain; a size change flushes the old frame first, then holds the rest
/// of the stream until CAPTURE is set up again.
static STUCK: sched::ksync::KWaitQueue = sched::ksync::KWaitQueue::new();

struct FakeStream {
    cur: Option<(u32, u32)>,
    held: Option<(u32, u32, u32, (u64, u64))>,
    out: VecDeque<(u32, u32, u32, (u64, u64))>,
    backlog: Option<(Vec<u8>, (u64, u64))>,
}

impl FakeStream {
    fn feed(&mut self, data: &[u8], ts: (u64, u64)) -> StreamPush {
        let bad = StreamPush { source: None, damaged: true };
        if data.len() < 16 || data.get(0..4) != Some(b"VDT1") { return bad; }
        let (w, h, seq) = (
            u16::from_le_bytes([data[4], data[5]]) as u32,
            u16::from_le_bytes([data[6], data[7]]) as u32,
            g32(data, 8),
        );
        if !(16..=4096).contains(&w) || !(16..=4096).contains(&h) { return bad; }
        // Byte 12 = 0xAA: a job that never completes (hardware hang). The wait must end on SIGKILL,
        // the way every sleeping wait of a real decode path does, and the picture is given up.
        if data.get(12) == Some(&0xAA) && self.cur == Some((w, h)) {
            STUCK.wait_event_killable_deadline(|| false, u64::MAX);
            return bad;
        }
        if self.cur != Some((w, h)) {
            if self.cur.is_some() { if let Some(f) = self.held.take() { self.out.push_back(f); } }
            self.cur = Some((w, h));
            self.backlog = Some((data.to_vec(), ts));
            return StreamPush { source: Some((w, h)), damaged: false };
        }
        if let Some(f) = self.held.replace((w, h, seq, ts)) { self.out.push_back(f); }
        StreamPush::default()
    }
}

impl StreamDec for FakeStream {
    fn push(&mut self, data: &[u8], ts: (u64, u64), _more: bool) -> StreamPush { self.feed(data, ts) }
    fn resume(&mut self) -> StreamPush {
        match self.backlog.take() { Some((d, ts)) => self.feed(&d, ts), None => StreamPush::default() }
    }
    fn has_backlog(&self) -> bool { self.backlog.is_some() }
    fn pending(&self) -> usize { self.out.len() }
    fn take(&mut self, dst: &mut [u8], bpl: u32, coded_h: u32) -> Option<((u64, u64), bool)> {
        let (w, h, seq, ts) = self.out.pop_front()?;
        STATEFUL.render(&Frame { w, h, seq }, dst, bpl, coded_h);
        Some((ts, false))
    }
    fn drain(&mut self) { if let Some(f) = self.held.take() { self.out.push_back(f); } }
    fn reset(&mut self, full: bool) {
        self.held = None;
        self.out.clear();
        self.backlog = None;
        if full { self.cur = None; }
    }
    fn drop_output(&mut self) { self.out.clear(); }
}

struct VdecStream;
static STREAMING: VdecStream = VdecStream;

impl M2mDriver for VdecStream {
    fn driver(&self) -> &'static str { "vdec-test" }
    fn card(&self) -> &'static str { "vdec-test streaming decoder" }
    fn bus(&self) -> &'static str { "platform:vdec-test-stream" }
    fn stateless(&self) -> bool { false }
    fn coded_fourcc(&self) -> u32 { STATEFUL.coded_fourcc() }
    fn coded_desc(&self) -> &'static str { "vdec-test stream" }
    fn ctrls(&self) -> &'static [CtrlDef] { &CTRLS_STATEFUL }
    fn out_size(&self, w: u32, h: u32) -> u32 { STATEFUL.out_size(w, h) }
    fn cap_layout(&self, w: u32, h: u32) -> (u32, u32, u32, u32) { STATEFUL.cap_layout(w, h) }
    fn parse(&self, _src: &[u8], _params: Option<&[u8]>) -> Option<Frame> { None }
    fn render(&self, f: &Frame, dst: &mut [u8], bpl: u32, coded_h: u32) { STATEFUL.render(f, dst, bpl, coded_h) }
    fn streaming(&self) -> bool { true }
    fn open_stream(&self) -> Result<Box<dyn StreamDec>, isize> {
        Ok(Box::new(FakeStream { cur: None, held: None, out: VecDeque::new(), backlog: None }))
    }
}

/// /dev/video13: the stateful VDT1 decoder with jobs that complete in the background: `submit` starts a
/// job, a kernel thread finishes it 60 ms later through `m2m::job_done` (byte 12 = 0xEE of the header:
/// the job fails). Menu controls exercise VIDIOC_QUERYMENU.
struct VdecAsync;
static ASYNC: VdecAsync = VdecAsync;

impl M2mDriver for VdecAsync {
    fn driver(&self) -> &'static str { "vdec-test" }
    fn card(&self) -> &'static str { "vdec-test async decoder" }
    fn bus(&self) -> &'static str { "platform:vdec-test-async" }
    fn stateless(&self) -> bool { false }
    fn coded_fourcc(&self) -> u32 { STATEFUL.coded_fourcc() }
    fn coded_desc(&self) -> &'static str { "vdec-test stream" }
    fn ctrls(&self) -> &'static [CtrlDef] { &CTRLS_ASYNC }
    fn out_size(&self, w: u32, h: u32) -> u32 { STATEFUL.out_size(w, h) }
    fn cap_layout(&self, w: u32, h: u32) -> (u32, u32, u32, u32) { STATEFUL.cap_layout(w, h) }
    fn cap_formats(&self) -> &'static [(u32, &'static str)] { &CAP_FORMATS }
    fn parse(&self, src: &[u8], params: Option<&[u8]>) -> Option<Frame> {
        let mut f = STATEFUL.parse(src, params)?;
        if src.get(12) == Some(&0xEE) { f.seq |= 1 << 31; }
        Some(f)
    }
    fn render(&self, f: &Frame, dst: &mut [u8], bpl: u32, coded_h: u32) {
        STATEFUL.render(&Frame { seq: f.seq & !(1 << 31), ..*f }, dst, bpl, coded_h)
    }
    fn menu(&self, id: u32, idx: u32) -> Option<MenuItem> {
        match id {
            CID_VDEC_MODE => MODES.get(idx as usize).map(|n| MenuItem::Name(n)),
            CID_VDEC_RATE => RATES.get(idx as usize).map(|v| MenuItem::Int(*v)),
            _ => None,
        }
    }
    fn asynchronous(&self) -> bool { true }
    fn submit(&self, open: u32, job: u32, f: &Frame) -> bool {
        let ok = f.seq & (1 << 31) == 0;
        sched::kthread::spawn("vdecjob", move || {
            sched::kthread::msleep(60);
            m2m::job_done(open, job, ok);
        }).is_some()
    }
}

pub(super) fn init(_port: u32) {
    let on = crate::boot_cmdline().unwrap_or("").split_ascii_whitespace().any(|t| t == "vdec.test=1");
    if !on { return; }
    // Without the nodes every test of the codec fails, so a fault here is not overlooked.
    if let Err(why) = m2m::check_two_planes() {
        drivers::pci::serial_debug(&alloc::format!("[vdec-test] no nodes, NV12M: {}\n", why));
        return;
    }
    m2m::register(DEV_VDEC, &STATEFUL);
    m2m::register(DEV_VDEC_SL, &STATELESS);
    register_node("/dev/video10", DEV_VDEC, VIDEO_MAJOR, 10);
    register_node("/dev/media1", DEV_MEDIA_SF, MEDIA_MAJOR, 1);
    register_node("/dev/video11", DEV_VDEC_SL, VIDEO_MAJOR, 11);
    m2m::register(DEV_VDEC_SS, &STREAMING);
    register_node("/dev/video12", DEV_VDEC_SS, VIDEO_MAJOR, 12);
    register_node("/dev/media3", DEV_MEDIA_SS, MEDIA_MAJOR, 3);
    m2m::register(DEV_VDEC_AS, &ASYNC);
    register_node("/dev/video13", DEV_VDEC_AS, VIDEO_MAJOR, 13);
    register_node("/dev/media4", DEV_MEDIA_AS, MEDIA_MAJOR, 4);
    register_node("/dev/media0", DEV_MEDIA, MEDIA_MAJOR, 0);
    register_node("/dev/media-request", DEV_REQ, MEDIA_MAJOR, 255);
}
