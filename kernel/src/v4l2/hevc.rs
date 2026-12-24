//! `rpi-hevc-dec`: the Pi 5 HEVC decoder as a V4L2 stateless m2m decoder, exposed like Linux
//! drivers/media/platform/raspberrypi/hevc_dec (rpi-6.12.y): /dev/video19 + media controller,
//! OUTPUT `V4L2_PIX_FMT_HEVC_SLICE`, the `V4L2_CID_STATELESS_HEVC_*` controls bound to requests,
//! frame-based decoding with Annex-B start codes, CAPTURE `NV12_COL128` (SAND128) or linear NV12.
//!
//! The translation of controls into hardware jobs lives in `drivers::rpi_hevc::stateless`; this file is
//! the node, the control table and the per-open session. Jobs run synchronously in the request queue /
//! QBUF path on the shared polled core (no IRQ yet), serialized by the core's lock.
//!
//! Gated by CONFIG_RPI_HEVC (`drv-rpi-hevc`). Off switch: `hevc.v4l2=0` on the kernel command line.

use super::m2m::{self, CtrlDef, DecodeJob, Frame, M2mDriver, FOURCC_NV12};
use super::*;
use super::hevc_core as stateless;
use core::sync::atomic::AtomicBool;
use drivers::rpi_hevc::{sand, sand30};

const CID_SPS: u32 = 0x00A4_0A90;
const CID_PPS: u32 = 0x00A4_0A91;
const CID_SLICE_PARAMS: u32 = 0x00A4_0A92;
const CID_SCALING_MATRIX: u32 = 0x00A4_0A93;
const CID_DECODE_PARAMS: u32 = 0x00A4_0A94;
const CID_DECODE_MODE: u32 = 0x00A4_0A95;
const CID_START_CODE: u32 = 0x00A4_0A96;
const CID_ENTRY_POINT_OFFSETS: u32 = 0x00A4_0A97;

const FOURCC_HEVC_SLICE: u32 = u32::from_le_bytes(*b"S265");
pub(crate) const FOURCC_NC12: u32 = u32::from_le_bytes(*b"NC12");
const FOURCC_NC30: u32 = u32::from_le_bytes(*b"NC30");
const MAX_SLICES: i64 = 600;

const DYN: u32 = 0x800;

static CTRLS: [CtrlDef; 8] = [
    CtrlDef { id: CID_SPS, ty: 0x270, name: "HEVC Sequence Parameter Set", min: 0, max: 0, step: 0, def: 0, flags: 0, elem_size: stateless::SPS_SIZE as u32 },
    CtrlDef { id: CID_PPS, ty: 0x271, name: "HEVC Picture Parameter Set", min: 0, max: 0, step: 0, def: 0, flags: 0, elem_size: stateless::PPS_SIZE as u32 },
    CtrlDef { id: CID_SLICE_PARAMS, ty: 0x272, name: "HEVC Slice Parameters", min: 0, max: MAX_SLICES, step: 1, def: 0, flags: DYN, elem_size: stateless::SLICE_SIZE as u32 },
    CtrlDef { id: CID_SCALING_MATRIX, ty: 0x273, name: "HEVC Scaling Matrix", min: 0, max: 0, step: 0, def: 0, flags: 0, elem_size: stateless::SCALING_SIZE as u32 },
    CtrlDef { id: CID_DECODE_PARAMS, ty: 0x274, name: "HEVC Decode Parameters", min: 0, max: 0, step: 0, def: 0, flags: 0, elem_size: stateless::DECODE_SIZE as u32 },
    // Menus: 1 = frame based / Annex B (the only modes of the hardware, as in Linux).
    CtrlDef { id: CID_DECODE_MODE, ty: 3, name: "HEVC Decode Mode", min: 1, max: 1, step: 1, def: 1, flags: 0, elem_size: 0 },
    CtrlDef { id: CID_START_CODE, ty: 3, name: "HEVC Start Code", min: 1, max: 1, step: 1, def: 1, flags: 0, elem_size: 0 },
    CtrlDef { id: CID_ENTRY_POINT_OFFSETS, ty: 0x102, name: "HEVC Entry Point Offsets", min: 0, max: 8192, step: 1, def: 0, flags: DYN, elem_size: 4 },
];

static FORMATS: [(u32, &str); 2] = [(FOURCC_NC12, "Y/UV 4:2:0 (128b cols)"), (FOURCC_NV12, "Y/UV 4:2:0")];

/// For a 10-bit SPS, as Linux: the packed 10-bit columns and nothing else.
static FORMATS_10: [(u32, &str); 1] = [(FOURCC_NC30, "10-bit Y/UV 4:2:0 (128b cols)")];

static SESSIONS: sched::ksync::KMutex<Vec<(u32, stateless::Session)>> = sched::ksync::KMutex::new(Vec::new());

/// `hevc.zerocopy=1`: SAND frames are decoded straight into the CAPTURE buffers (as Linux). Off by default.
static ZEROCOPY: AtomicBool = AtomicBool::new(false);

/// `hevc.main10=1` (or 2, see `hevc_stateful.rs`): Main10 streams are decoded into NC30. Off by default: a 10-bit
/// stream then finds no CAPTURE format of its depth and the client decodes in software.
static MAIN10: AtomicBool = AtomicBool::new(false);

struct RpiHevc;
static DRIVER: RpiHevc = RpiHevc;

fn align(v: u32, a: u32) -> u32 { (v + a - 1) / a * a }

impl M2mDriver for RpiHevc {
    fn driver(&self) -> &'static str { "rpi-hevc-dec" }
    fn card(&self) -> &'static str { "rpi-hevc-dec" }
    fn bus(&self) -> &'static str { "platform:rpi-hevc-dec" }
    fn stateless(&self) -> bool { true }
    fn coded_fourcc(&self) -> u32 { FOURCC_HEVC_SLICE }
    fn coded_desc(&self) -> &'static str { "HEVC Parsed Slice Data" }
    fn ctrls(&self) -> &'static [CtrlDef] { &CTRLS }
    fn out_size(&self, w: u32, h: u32) -> u32 { (w * h).clamp(256 << 10, 8 << 20) }
    fn cap_layout(&self, w: u32, h: u32) -> (u32, u32, u32, u32) { self.cap_layout_for(FOURCC_NV12, w, h) }
    fn cap_formats(&self) -> &'static [(u32, &'static str)] { &FORMATS }
    fn cap_formats_for(&self, ctrls: &[(u32, Vec<u8>)]) -> &'static [(u32, &'static str)] {
        let ten = ctrls.iter().any(|(id, v)| *id == CID_SPS && v.len() >= stateless::SPS_SIZE && v[6] == 2 && v[7] == 2);
        if ten && MAIN10.load(Ordering::Relaxed) { &FORMATS_10 } else { &FORMATS }
    }
    fn cap_layout_for(&self, fourcc: u32, w: u32, h: u32) -> (u32, u32, u32, u32) {
        if fourcc == FOURCC_NC30 {
            // As NC12, with 96 samples in a column of 128 bytes; Linux reports the width in whole columns.
            return (sand30::col_rows(h), sand30::frame_bytes(w, h) as u32, sand30::linux_width(w), sand30::luma_rows(h));
        }
        if fourcc == FOURCC_NC12 {
            // One plane. rpi-ffmpeg turns `bytesperline` into DRM SAND128_COL_HEIGHT, the rows between two
            // columns (luma then chroma rows, so 3/2 of the luma rows), and puts the chroma plane `height * 128`
            // bytes into a column, so the reported height is the luma rows of one column.
            let rows = sand::luma_rows(h);
            (rows * 3 / 2, sand::frame_bytes(w, h) as u32, w, rows)
        } else {
            let bpl = align(w, 32);
            (bpl, bpl * h * 3 / 2, w, h)
        }
    }
    fn open(&self) -> Result<(), isize> {
        if stateless::stateless_init() { Ok(()) } else { Err(ENODEV) }
    }
    fn release(&self, open: u32) {
        let mut l = SESSIONS.lock();
        if let Some(i) = l.iter().position(|(o, _)| *o == open) { l.remove(i); }
    }
    fn parse(&self, _src: &[u8], _params: Option<&[u8]>) -> Option<Frame> { None }
    fn render(&self, _f: &Frame, _dst: &mut [u8], _bpl: u32, _coded_h: u32) {}
    fn hooked(&self) -> bool { true }
    fn decode(&self, j: &mut DecodeJob) -> bool {
        let ctrls = j.ctrls;
        let get = |id: u32| ctrls.iter().find(|(i, _)| *i == id).map(|(_, v)| v.as_slice());
        let (Some(sps), Some(pps), Some(slices), Some(dec)) = (get(CID_SPS), get(CID_PPS), get(CID_SLICE_PARAMS), get(CID_DECODE_PARAMS)) else {
            drivers::pci::serial_debug("[hevc] v4l2: request lacks SPS/PPS/SLICE_PARAMS/DECODE_PARAMS\n");
            return false;
        };
        let keep = AtomicBool::new(false);
        let bufs: Vec<stateless::CapBuf> = if ZEROCOPY.load(Ordering::Relaxed) {
            j.caps.iter().map(|&(phys, cap)| stateless::CapBuf { phys, cap }).collect()
        } else { Vec::new() };
        let fin = stateless::FrameIn { sand30: j.fourcc == FOURCC_NC30, cap_bufs: &bufs, keep: &keep, src: j.src, sps, pps, slices, scaling: get(CID_SCALING_MATRIX), dec, cap_idx: j.cap_idx, cap_ts: j.cap_ts };
        let (w, h, bpl, fourcc) = (j.w, j.h, j.bpl as usize, j.fourcc);
        let out = if fourcc == FOURCC_NC12 || fourcc == FOURCC_NC30 { stateless::Out::Col128(&mut *j.dst) }
                  else { stateless::Out::Nv12 { dst: &mut *j.dst, bpl, uv_off: bpl * h as usize } };
        let _ = w;
        let mut l = SESSIONS.lock();
        let i = match l.iter().position(|(o, _)| *o == j.open) {
            Some(i) => i,
            None => { l.push((j.open, stateless::Session::new())); l.len() - 1 }
        };
        let r = stateless::decode(&mut l[i].1, &fin, out);
        j.keep = keep.load(Ordering::Acquire);
        match r {
            Ok(()) => true,
            Err(e) => { drivers::pci::serial_debug(&alloc::format!("[hevc] v4l2: decode failed: {}\n", e)); false }
        }
    }
    fn cap_limit(&self) -> usize { if ZEROCOPY.load(Ordering::Relaxed) { 1 << 32 } else { usize::MAX } }
}

pub(super) fn init(_port: u32) {
    let cmd = crate::boot_cmdline().unwrap_or("");
    if cmd.split_ascii_whitespace().any(|t| t == "hevc.v4l2=0") { return; }
    if cmd.split_ascii_whitespace().any(|t| t == "hevc.zerocopy=1") {
        ZEROCOPY.store(true, Ordering::Relaxed);
        drivers::pci::serial_debug("[hevc] v4l2: zero-copy NC12 capture on\n");
    }
    if cmd.split_ascii_whitespace().any(|t| t == "hevc.main10=1" || t == "hevc.main10=2") {
        MAIN10.store(true, Ordering::Relaxed);
        drivers::pci::serial_debug("[hevc] v4l2: Main10 (NC30 capture) on\n");
    }
    m2m::register(DEV_HEVC, &DRIVER);
    // Raspberry Pi OS: /dev/video19 (rpi-hevc-dec) behind a media device.
    register_node("/dev/video19", DEV_HEVC, VIDEO_MAJOR, HEVC_VIDEO_MINOR);
    register_node("/dev/media2", DEV_MEDIA_HEVC, MEDIA_MAJOR, HEVC_MEDIA_MINOR);
    if !cmd.split_ascii_whitespace().any(|t| t == "vdec.test=1") {
        register_node("/dev/media-request", DEV_REQ, MEDIA_MAJOR, 255);
    }
}
