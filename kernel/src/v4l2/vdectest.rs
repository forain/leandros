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

use super::m2m::{self, CtrlDef, Frame, M2mDriver};
use super::*;

pub(crate) const CID_MIN_BUFFERS_FOR_CAPTURE: u32 = 0x0098_0927;
pub(crate) const CID_VDEC_PARAMS: u32 = 0x00A4_0FF0;

static CTRLS_STATEFUL: [CtrlDef; 1] = [
    CtrlDef { id: CID_MIN_BUFFERS_FOR_CAPTURE, ty: 1, name: "Minimum Number of Capture Buffers",
              min: 1, max: 32, step: 1, def: 2, flags: 0x4, elem_size: 0 },
];
static CTRLS_STATELESS: [CtrlDef; 1] = [
    CtrlDef { id: CID_VDEC_PARAMS, ty: 0x100, name: "vdec-test Frame Parameters",
              min: 0, max: 255, step: 1, def: 0, flags: 0, elem_size: 16 },
];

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

pub(super) fn init(_port: u32) {
    let on = crate::boot_cmdline().unwrap_or("").split_ascii_whitespace().any(|t| t == "vdec.test=1");
    if !on { return; }
    m2m::register(DEV_VDEC, &STATEFUL);
    m2m::register(DEV_VDEC_SL, &STATELESS);
    register_node("/dev/video10", DEV_VDEC, VIDEO_MAJOR, 10);
    register_node("/dev/video11", DEV_VDEC_SL, VIDEO_MAJOR, 11);
    register_node("/dev/media0", DEV_MEDIA, MEDIA_MAJOR, 0);
    register_node("/dev/media-request", DEV_REQ, MEDIA_MAJOR, 255);
}
