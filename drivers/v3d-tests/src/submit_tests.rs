//! SUBMIT_CL argument parsing, the MULTI_SYNC extension chain, and the self-test CL image.
use crate::v3d::selftest_cl::*;
use crate::v3d::submit::*;
use std::collections::HashMap;

fn args(f: impl FnOnce(&mut [u8; 72])) -> ClArgs {
    let mut b = [0u8; 72];
    b[8..12].copy_from_slice(&0x2000u32.to_le_bytes());
    b[12..16].copy_from_slice(&0x2100u32.to_le_bytes());
    f(&mut b);
    ClArgs::parse(&b)
}
fn put32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_le_bytes()); }
fn put64(b: &mut [u8], o: usize, v: u64) { b[o..o + 8].copy_from_slice(&v.to_le_bytes()); }

/// A fake user address space.
struct Mem(HashMap<u64, Vec<u8>>);
impl Mem {
    fn read(&self, a: u64, buf: &mut [u8]) -> bool {
        for (&base, v) in &self.0 {
            if a >= base && a + buf.len() as u64 <= base + v.len() as u64 {
                let o = (a - base) as usize;
                buf.copy_from_slice(&v[o..o + buf.len()]);
                return true;
            }
        }
        false
    }
}
fn sems(handles: &[u32]) -> Vec<u8> {
    let mut v = vec![0u8; 32 * handles.len()];
    for (i, &h) in handles.iter().enumerate() { put32(&mut v, i * 32, h); }
    v
}
fn ms(next: u64, ins: u64, outs: u64, n_in: u32, n_out: u32, stage: u32) -> Vec<u8> {
    let mut v = vec![0u8; 48];
    put64(&mut v, 0, next); put32(&mut v, 8, EXT_ID_MULTI_SYNC);
    put64(&mut v, 16, ins); put64(&mut v, 24, outs);
    put32(&mut v, 32, n_in); put32(&mut v, 36, n_out); put32(&mut v, 40, stage);
    v
}

#[test]
fn parse_offsets_match_uapi() {
    let a = args(|b| {
        for i in 0..10 { put32(b, i * 4, 0x100 + i as u32); }
        put64(b, 40, 0xdead_beef_0000); put32(b, 48, 3); put32(b, 52, 1); put32(b, 56, 0); put64(b, 64, 0);
    });
    assert_eq!((a.bcl_start, a.rcl_end, a.in_sync_bcl, a.in_sync_rcl, a.out_sync, a.qts), (0x100, 0x103, 0x104, 0x105, 0x106, 0x109));
    assert_eq!((a.bo_handles, a.bo_handle_count, a.flags), (0xdead_beef_0000, 3, SUBMIT_CL_FLUSH_CACHE));
}

#[test]
fn validate_rejects_bad_args() {
    assert!(args(|_| {}).validate().is_ok());
    assert_eq!(args(|b| put32(b, 60, 1)).validate(), Err(SubmitError::Inval));
    assert_eq!(args(|b| put32(b, 52, 4)).validate(), Err(SubmitError::Inval));
    assert_eq!(args(|b| put32(b, 52, SUBMIT_EXTENSION)).validate(), Err(SubmitError::Inval), "flag without chain");
    assert_eq!(args(|b| put64(b, 64, 0x1000)).validate(), Err(SubmitError::Inval), "chain without flag");
    assert_eq!(args(|b| { put32(b, 0, 0x10); put32(b, 4, 0x8); }).validate(), Err(SubmitError::Inval));
    assert_eq!(args(|b| put32(b, 12, 0x2000)).validate(), Err(SubmitError::Inval), "empty RCL");
}

#[test]
fn legacy_syncs_without_extension() {
    let a = args(|b| { put32(b, 16, 5); put32(b, 20, 6); put32(b, 24, 7); });
    let p = plan_syncs(&a, &mut |_, _| panic!("no user reads")).unwrap();
    assert_eq!((p.bin_in, p.render_in, p.out, p.multisync), (vec![5], vec![6], vec![7], false));
}

#[test]
fn multisync_routes_by_wait_stage_and_ignores_legacy() {
    for (stage, bin, render) in [(QUEUE_BIN, vec![11, 12], vec![]), (QUEUE_RENDER, vec![], vec![11, 12])] {
        let mem = Mem(HashMap::from([(0x1000, ms(0, 0x2000, 0x3000, 2, 1, stage)), (0x2000, sems(&[11, 12])), (0x3000, sems(&[21]))]));
        let a = args(|b| { put32(b, 16, 5); put32(b, 20, 6); put32(b, 24, 7); put32(b, 52, SUBMIT_EXTENSION); put64(b, 64, 0x1000); });
        let p = plan_syncs(&a, &mut |x, buf| mem.read(x, buf)).unwrap();
        assert_eq!((p.bin_in, p.render_in, p.out, p.multisync), (bin, render, vec![21], true));
    }
}

#[test]
fn multisync_rejects_timelines_unknown_ids_dupes_and_faults() {
    let base = |stage| HashMap::from([(0x1000u64, ms(0, 0x2000, 0, 1, 0, stage)), (0x2000, sems(&[11]))]);
    let a = args(|b| { put32(b, 52, SUBMIT_EXTENSION); put64(b, 64, 0x1000); });
    let mut m = base(0); put64(m.get_mut(&0x2000).unwrap(), 8, 1); // point != 0
    assert_eq!(plan_syncs(&a, &mut |x, buf| Mem(m.clone()).read(x, buf)), Err(SubmitError::Inval));
    let mut m = base(0); put32(m.get_mut(&0x1000).unwrap(), 8, 2); // unknown id
    assert_eq!(plan_syncs(&a, &mut |x, buf| Mem(m.clone()).read(x, buf)), Err(SubmitError::Inval));
    let mut m = base(0); put64(m.get_mut(&0x1000).unwrap(), 0, 0x1000); // chained to itself: dup
    assert_eq!(plan_syncs(&a, &mut |x, buf| Mem(m.clone()).read(x, buf)), Err(SubmitError::Inval));
    let m = base(9); // wait_stage out of range
    assert_eq!(plan_syncs(&a, &mut |x, buf| Mem(m.clone()).read(x, buf)), Err(SubmitError::Inval));
    let m = HashMap::from([(0x1000u64, ms(0, 0x9000, 0, 1, 0, 0))]);
    assert_eq!(plan_syncs(&a, &mut |x, buf| Mem(m.clone()).read(x, buf)), Err(SubmitError::Fault));
}

#[test]
fn crc32_reference_vector() {
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    let img: Vec<u8> = (0..W * H).flat_map(|_| CLEAR_COLOR.to_le_bytes()).collect();
    assert_eq!(crc32(&img), selftest_expected_crc());
}

#[test]
fn selftest_cl_layout_and_patching() {
    let va = 0x0040_0000u32;
    let mut bo = vec![0u8; BO_SIZE];
    let (rs, re) = selftest_fill(&mut bo, va);
    assert_eq!((rs, re), (va, va + RCL.len() as u32));
    let rd = |o: usize| u32::from_le_bytes([bo[o], bo[o + 1], bo[o + 2], bo[o + 3]]);
    // First packet: TILE_RENDERING_MODE_CFG (Common), opcode 121, sub_id 0, 1 RT, 64x64, 32x32 tiles.
    assert_eq!(bo[0], 121);
    assert_eq!(bo[1] & 0x7, 0);
    assert_eq!(u16::from_le_bytes([bo[2], bo[3]]), 64);
    assert_eq!(u16::from_le_bytes([bo[4], bo[5]]), 64);
    // Every patched word now points into the BO at its intended offset.
    let targets: Vec<u32> = PATCHES.iter().map(|&p| rd(p) & !0x3f).collect();
    assert!(targets.contains(&(va + TLB_OFF as u32)));
    assert!(targets.contains(&(va + GTL_OFF as u32)));
    assert!(PATCHES.iter().any(|&p| rd(p) == va + GTL_OFF as u32 + GTL.len() as u32), "tile list end (unaligned, full word)");
    assert!(targets.contains(&(va + IMG_OFF as u32)));
    // Generic tile list ends with END_OF_TILE_MARKER (27), RETURN_FROM_SUB_LIST (18); RCL with END_OF_RENDERING (13).
    assert_eq!(&GTL[GTL.len() - 2..], &[27, 18]);
    assert_eq!(RCL[RCL.len() - 1], 13);
    assert!(IMG_OFF + (STRIDE * H) as usize <= BO_SIZE);
}

// ── phase D: SUBMIT_TFU / SUBMIT_CSD ──

fn le(buf: &mut [u8], o: usize, v: u32) { buf[o..o + 4].copy_from_slice(&v.to_le_bytes()); }

#[test]
fn tfu_args_layout() {
    let mut b = [0u8; SUBMIT_TFU_SIZE];
    for i in 0..7 { le(&mut b, 4 * i, 0x100 + i as u32); }
    for i in 0..4 { le(&mut b, 28 + 4 * i, 0x200 + i as u32); }
    le(&mut b, 44, 11); le(&mut b, 48, 12); le(&mut b, 52, 0); le(&mut b, 56, 14);
    le(&mut b, 60, 21); le(&mut b, 64, 22); le(&mut b, 68, SUBMIT_EXTENSION); le(&mut b, 72, 0xdead0);
    le(&mut b, 80, 0x8_6000);
    let a = TfuArgs::parse(&b);
    let r = a.regs;
    assert_eq!((r.icfg, r.iia, r.iis, r.ica, r.iua, r.ioa, r.ios), (0x100, 0x101, 0x102, 0x103, 0x104, 0x105, 0x106));
    assert_eq!(r.coef, [0x200, 0x201, 0x202, 0x203]);
    assert_eq!(r.ioc, 0x8_6000, "v71.ioc at 80");
    assert_eq!(a.handles(), vec![11, 12], "list ends at the first 0");
    assert_eq!((a.in_sync, a.out_sync, a.extensions), (21, 22, 0xdead0));
    assert!(a.validate().is_ok());
    le(&mut b, 68, 1); // FLUSH_CACHE is not a TFU flag
    assert_eq!(TfuArgs::parse(&b).validate(), Err(SubmitError::Inval));
    le(&mut b, 68, 0); // extension pointer without the flag
    assert_eq!(TfuArgs::parse(&b).validate(), Err(SubmitError::Inval));
}

// TFU address-range checks. BO spans are (va, size).
const DST: (u64, u64) = (0x10_0000, 0x10_000);
const SRC: (u64, u64) = (0x20_0000, 0x8_000);

fn tfu(ios: u32, ioa: u32, iia: u32, h0: u32, h1: u32) -> TfuArgs {
    let mut b = [0u8; SUBMIT_TFU_SIZE];
    le(&mut b, 24, ios); le(&mut b, 20, ioa); le(&mut b, 4, iia);
    le(&mut b, 44, h0); le(&mut b, 48, h1);
    TfuArgs::parse(&b)
}

/// V3D 7.1 TFU job as Mesa programs it: `otype` output type, `ifmt` ICFG IFORMAT (0 raster, 3 LT,
/// 4 UB1, 5 UB2, 6/7 UIF), `ofmt` IOC FORMAT (3 LT .. 7 UIF XOR), `iis`/`ostride` the IIS and
/// IOC strides, `mm` = NUMMM, `dimtw`.
#[derive(Clone, Copy)]
struct J { otype: u32, ifmt: u32, ofmt: u32, w: u32, h: u32, iis: u32, ostride: u32, mm: u32, dimtw: bool, ioa: u32, iia: u32 }
impl J {
    fn new(otype: u32, ifmt: u32, ofmt: u32, w: u32, h: u32) -> J {
        J { otype, ifmt, ofmt, w, h, iis: 0, ostride: 0, mm: 0, dimtw: false, ioa: DB, iia: SB }
    }
    fn args(&self) -> TfuArgs {
        let mut b = [0u8; SUBMIT_TFU_SIZE];
        le(&mut b, 0, (self.ifmt << 23) | (self.otype << 16));
        le(&mut b, 4, self.iia);
        le(&mut b, 8, self.iis);
        le(&mut b, 20, self.ioa);
        le(&mut b, 24, (self.h << 16) | self.w);
        le(&mut b, 80, (self.ostride << 16) | (self.ofmt << 12) | (self.mm << 4) | self.dimtw as u32);
        le(&mut b, 44, 1); le(&mut b, 48, 2);
        TfuArgs::parse(&b)
    }
    /// Check against a destination BO of `dsz` bytes at `DB` and a source BO of `ssz` bytes at `SB`.
    fn run(&self, dsz: u64, ssz: u64) -> Result<(), SubmitError> {
        self.args().check(Some((DB as u64, dsz)), Some((SB as u64, ssz)))
    }
}
const DB: u32 = 0x1000_0000;
const SB: u32 = 0x3000_0000;

#[test]
fn tfu_zero_args_rejected() {
    let a = tfu(0, 0, 0, 1, 2);
    assert_eq!(a.check(Some(DST), Some(SRC)), Err(SubmitError::Inval), "zero ios");
    let a = tfu(0, 0, 0, 0, 0);
    assert_eq!(a.check(None, None), Err(SubmitError::Inval), "no BO at all");
    let j = J::new(4, 0, 6, 16, 16);
    assert_eq!(j.args().check(None, None), Err(SubmitError::Inval), "no dst BO");
    for (w, h) in [(0, 16), (16, 0)] {
        let j = J { iis: 16, ostride: 2, ..J::new(4, 0, 6, w, h) };
        assert_eq!(j.run(1 << 20, 1 << 20), Err(SubmitError::Inval), "{w}x{h}");
    }
    // The all-zero job that once swept the shared address space.
    assert_eq!(tfu(0, 0, 0, 1, 2).check(Some(DST), Some(SRC)), Err(SubmitError::Inval));
}

#[test]
fn tfu_unsupported_formats_rejected() {
    let ok = J { iis: 16, ostride: 2, ..J::new(4, 0, 6, 16, 16) };
    assert!(ok.run(1 << 20, 1 << 20).is_ok());
    for otype in [26, 27, 28, 39, 40, 48, 64, 116, 127] { // R1, S8, S16, YCbCr, BC, ASTC, unknown
        assert_eq!(J { otype, ..ok }.run(1 << 20, 1 << 20), Err(SubmitError::Inval), "otype {otype}");
    }
    for ifmt in [1, 2, 8, 10, 11, 12, 14, 15, 16, 31] { // sand, reserved, Mesa 25's wrong 11..15
        assert_eq!(J { ifmt, ..ok }.run(1 << 20, 1 << 20), Err(SubmitError::Inval), "ifmt {ifmt}");
    }
    for ofmt in [1, 2] {
        assert_eq!(J { ofmt, ..ok }.run(1 << 20, 1 << 20), Err(SubmitError::Inval), "ofmt {ofmt}");
    }
    // A UIF column shorter than the image.
    assert_eq!(J { ostride: 1, ..ok }.run(1 << 20, 1 << 20), Err(SubmitError::Inval));
    assert_eq!(J { iis: 1, ifmt: 6, ..ok }.run(1 << 20, 1 << 20), Err(SubmitError::Inval));
}

/// (otype, bytes per texel) of every supported output type.
const TYPES: &[(u32, u64)] = &[
    (0, 1), (1, 1), (25, 1), (2, 2), (3, 2), (6, 2), (7, 2), (8, 2), (10, 2), (11, 2), (16, 2),
    (4, 4), (5, 4), (9, 4), (12, 4), (13, 4), (17, 4), (19, 4), (20, 4), (29, 4),
    (14, 8), (15, 8), (18, 8), (30, 8), (32, 8), (33, 8), (34, 8), (35, 8),
    (31, 16), (36, 16), (37, 16), (38, 16),
    // V3D 7.1 integer formats: v3dv copies use the UINT type of the texel size (RGBA8UI = 101).
    (96, 1), (97, 1), (98, 2), (99, 2), (100, 4), (101, 4), (102, 2), (103, 2), (104, 4), (105, 4),
    (106, 8), (107, 8), (108, 4), (109, 4), (110, 8), (111, 8), (112, 16), (113, 16), (114, 4), (115, 2),
];

/// Independent (utile w, h) for a texel size, from the 64-byte utile.
fn ut(cpp: u64) -> (u64, u64) { match cpp { 1 => (8, 8), 2 => (8, 4), 4 => (4, 4), 8 => (4, 2), _ => (2, 2) } }
fn up(v: u64, a: u64) -> u64 { (v + a - 1) / a * a }

#[test]
fn tfu_every_format_and_tiling_dst_extent() {
    for &(otype, cpp) in TYPES {
        let (uw, uh) = ut(cpp);
        let (w, h) = (45u64, 37u64);
        // (IOC format, stride field, exact bytes the image allocation takes)
        let uif_rows = up(h, 2 * uh) / (2 * uh);
        let cases: [(u32, u32, u64); 5] = [
            (3, 0, up(w, uw) * up(h, uh) * cpp),
            (4, 0, up(w, 2 * uw) * up(h, 2 * uh) * cpp),
            (5, 0, up(w, 4 * uw) * up(h, 2 * uh) * cpp),
            (6, uif_rows as u32, up(w, 8 * uw) * uif_rows * 2 * uh * cpp),
            (7, uif_rows as u32 + 1, up(w, 8 * uw) * (uif_rows + 1) * 2 * uh * cpp), // padded column
        ];
        for (ofmt, stride, bytes) in cases {
            let j = J { ostride: stride, iis: 64, ..J::new(otype, 0, ofmt, w as u32, h as u32) };
            // The source is a raster image of the same texels (stride 64).
            let ssz = ((h - 1) * 64 + w) * cpp;
            assert_eq!(j.run(bytes, ssz), Ok(()), "otype {otype} ofmt {ofmt} exact");
            assert_eq!(j.run(bytes - 1, ssz), Err(SubmitError::Inval), "otype {otype} ofmt {ofmt} dst one byte short");
            assert_eq!(j.run(bytes + 4096, ssz), Ok(()), "otype {otype} ofmt {ofmt} larger BO");
            assert_eq!(j.run(bytes, ssz - 1), Err(SubmitError::Inval), "otype {otype} ofmt {ofmt} src one byte short");
            // Starting one 64-byte unit late pushes the end past the BO.
            let late = J { ioa: DB + 64, ..j };
            assert_eq!(late.run(bytes, ssz), Err(SubmitError::Inval), "otype {otype} ofmt {ofmt} shifted");
            // Starting before the BO.
            let early = J { ioa: DB - 64, ..j };
            assert_eq!(early.run(bytes + 64, ssz), Err(SubmitError::Inval), "otype {otype} ofmt {ofmt} before BO");
        }
    }
}

#[test]
fn tfu_every_source_tiling_extent() {
    // RGBA8 (cpp 4: utile 4x4, UIF block 8x8) 45x37 read in every layout, written LINEARTILE.
    let (w, h, cpp) = (45u64, 37u64, 4u64);
    let uif_rows = up(h, 8) / 8;
    let cases: [(u32, u32, u64); 6] = [
        (0, 50, ((h - 1) * 50 + w) * cpp),
        (3, 0, up(w, 4) * up(h, 4) * cpp),
        (4, 0, up(w, 8) * up(h, 8) * cpp),
        (5, 0, up(w, 16) * up(h, 8) * cpp),
        (6, uif_rows as u32, up(w, 32) * uif_rows * 8 * cpp),
        (7, uif_rows as u32 + 2, up(w, 32) * (uif_rows + 2) * 8 * cpp),
    ];
    let dbytes = up(w, 4) * up(h, 4) * cpp;
    for (ifmt, iis, bytes) in cases {
        let j = J { iis, ..J::new(4, ifmt, 3, w as u32, h as u32) };
        assert_eq!(j.run(dbytes, bytes), Ok(()), "ifmt {ifmt} exact");
        assert_eq!(j.run(dbytes, bytes - 1), Err(SubmitError::Inval), "ifmt {ifmt} one byte short");
        let late = J { iia: SB + 64, ..j };
        assert_eq!(late.run(dbytes, bytes), Err(SubmitError::Inval), "ifmt {ifmt} shifted");
        let early = J { iia: SB - 64, ..j };
        assert_eq!(early.run(dbytes, bytes + 64), Err(SubmitError::Inval), "ifmt {ifmt} before BO");
    }
    // A raster stride far beyond the BO.
    let j = J { iis: 0xffff, ..J::new(4, 0, 3, w as u32, h as u32) };
    assert_eq!(j.run(dbytes, 1 << 20), Err(SubmitError::Inval));
}

/// The job of `hevcstatelesstest` (gpu.rs): 128-byte rows as RGBA8 to UIF take exactly the bytes they read, so the whole
/// decoded frame is compared and a buffer of the same size is enough.
#[test]
fn tfu_whole_buffer_as_rows() {
    for rows in [8u32, 360, 4096] {
        let j = J { iis: 32, ostride: rows / 8, ..J::new(4, 0, 6, 32, rows) };
        let bytes = rows as u64 * 128;
        assert_eq!(j.run(bytes, bytes), Ok(()), "{rows} rows");
        assert_eq!(j.run(bytes - 1, bytes), Err(SubmitError::Inval), "{rows} rows, short destination");
        assert_eq!(j.run(bytes, bytes - 1), Err(SubmitError::Inval), "{rows} rows, short source");
    }
}

/// The two jobs a Pi 5 refused in `hevcstatelesstest` (icfg, iia, ioa, ios, ioc from its kernel log). They are right: the
/// source is an imported decoder buffer, for which the caller of `check` had no span. With the span they pass, and only then.
#[test]
fn tfu_imported_decoder_frame_from_the_pi_log() {
    for (ioa, ios, ioc, len) in [(0x34ce000u32, 0x1800020u32, 0x306000u32, 0xc000u64), (0x3497000, 0x1380020, 0x276000, 0x9c00)] {
        let iia = 0x3438000u32;
        let mut b = [0u8; SUBMIT_TFU_SIZE];
        for (o, v) in [(0, 0x40000), (4, iia), (8, 32), (20, ioa), (24, ios), (44, 1), (48, 2), (80, ioc)] { le(&mut b, o, v); }
        let a = TfuArgs::parse(&b);
        let (d, s) = (ioa as u64, iia as u64);
        assert_eq!(tfu_src_extent(&a.regs), Some((len, 4)));
        assert_eq!(tfu_dst_extent(&a.regs), Some((0, len)));
        assert_eq!(a.check(Some((d, len)), None), Err(SubmitError::Inval), "no span for the source");
        assert_eq!(a.check(Some((d, len)), Some((s, 0x10000))), Ok(()), "a 64 KiB decoder buffer");
        assert_eq!(a.check(Some((d, len)), Some((s, len))), Ok(()));
        assert_eq!(a.check(Some((d, len)), Some((s, len - 1))), Err(SubmitError::Inval), "reads past the source");
        assert_eq!(a.check(Some((d, len)), Some((s + 0x1000, 0x10000))), Err(SubmitError::Inval), "reads before the source");
        assert_eq!(a.check(Some((d, len - 1)), Some((s, 0x10000))), Err(SubmitError::Inval), "writes past the destination");
    }
}

#[test]
fn tfu_source_in_other_bo_or_nowhere() {
    let j = J { iis: 16, ostride: 2, ..J::new(4, 0, 6, 16, 16) };
    let dsz = 4 * 2 * 256u64; // 16x16 RGBA8 UIF: width padded to 4 columns of 2 blocks
    assert_eq!(j.run(dsz, 16 * 16 * 4), Ok(()));
    // IIA in neither BO.
    for iia in [0u32, SB - 4096, SB + 0x10_0000, 0x7000_0000] {
        assert_eq!(J { iia, ..j }.run(dsz, 16 * 16 * 4), Err(SubmitError::Inval), "iia {iia:#x}");
    }
    // One handle only: the source must be inside the destination BO (mipmap generation).
    let same = J { iia: DB, ..j };
    assert_eq!(same.args().check(Some((DB as u64, 1 << 16)), None), Ok(()));
    assert_eq!(j.args().check(Some((DB as u64, 1 << 16)), None), Err(SubmitError::Inval));
    // IIA near the end of the destination BO: runs past it.
    let tail = J { iia: DB + (1 << 16) - 64, ..j };
    assert_eq!(tail.args().check(Some((DB as u64, 1 << 16)), None), Err(SubmitError::Inval));
}

#[test]
fn tfu_legit_mesa_uploads_pass() {
    // gallium glTexSubImage2D 256x256 RGBA8 raster -> UIF level 0, tight BOs (alloc = 256 x 256 x 4).
    let j = J { iis: 256, ostride: 32, ..J::new(4, 0, 6, 256, 256) };
    assert_eq!(j.run(256 * 256 * 4, 256 * 256 * 4), Ok(()));
    // 100x60 RGBA8: UIF column = 8 blocks, width padded to 128.
    let j = J { iis: 100, ostride: 8, ..J::new(4, 0, 6, 100, 60) };
    assert_eq!(j.run(128 * 64 * 4, 100 * 60 * 4), Ok(()));
    assert_eq!(j.run(128 * 64 * 4 - 1, 100 * 60 * 4), Err(SubmitError::Inval));
    // UIF -> UIF copy with a padded source column (v3dv image-to-image).
    let j = J { iis: 12, ostride: 8, ..J::new(4, 6, 6, 100, 60) };
    assert_eq!(j.run(128 * 64 * 4, 128 * 96 * 4), Ok(()));
    // Small image: 8x8 R8 into LINEARTILE (one utile).
    let j = J { iis: 8, ..J::new(0, 0, 3, 8, 8) };
    assert_eq!(j.run(64, 64), Ok(()));
    // Tail of a larger BO: the image sits at the very end.
    let j = J { iis: 256, ostride: 32, ioa: DB + 0x10_0000, ..J::new(4, 0, 6, 256, 256) };
    assert_eq!(j.run(0x10_0000 + 256 * 256 * 4, 256 * 256 * 4), Ok(()));
    assert_eq!(j.run(0x10_0000 + 256 * 256 * 4 - 1, 256 * 256 * 4), Err(SubmitError::Inval));
    // ETC2 RGB8 (8-byte blocks): 64x64 texels = 16x16 blocks.
    let j = J { iis: 16, ostride: 4, ..J::new(32, 0, 6, 16, 16) };
    // 8-byte blocks: utile 4x2, UIF block 8x4: 4 block rows per column, width padded to 32.
    let bytes = 32 * 16 * 8;
    assert_eq!(j.run(bytes, 16 * 16 * 8), Ok(()));
    assert_eq!(j.run(bytes - 1, 16 * 16 * 8), Err(SubmitError::Inval));
}

#[test]
fn tfu_mipmapped_chain_below_ioa() {
    // 1024x1024 RGBA8 full chain (11 levels), Mesa layout: level 0 at the top, levels 10..1 below
    // it (4 MiB at the top, 1398208 bytes of smaller levels, level 0 page aligned to 1400832).
    let below = 1398208u64;
    let top = 4u64 << 20;
    let mk = |dimtw: bool, ioa: u64| J { iis: 1024, ostride: 128, mm: 10, dimtw, ioa: (DB as u64 + ioa) as u32, ..J::new(4, 0, 6, 1024, 1024) };
    // !DIMTW: level 0 at IOA, the chain below it, in a BO laid out as Mesa does.
    let j = mk(false, 1400832);
    assert_eq!(j.run(1400832 + top, 1 << 22), Ok(()));
    assert_eq!(j.run(1400832 + top - 1, 1 << 22), Err(SubmitError::Inval), "BO one byte short at the end");
    // A gap of zero is the tightest legal layout; 64 bytes less cannot hold the chain.
    assert_eq!(mk(false, below).run(below + top, 1 << 22), Ok(()));
    assert_eq!(mk(false, below - 64).run(below + top, 1 << 22), Err(SubmitError::Inval), "chain starts before the BO");
    assert_eq!(mk(false, 0).run(top, 1 << 22), Err(SubmitError::Inval), "chain below a BO that starts at IOA");
    // The same chain written without level 0 (mipmap generation, level 0 is the source in the
    // same BO): only the levels below are written.
    let g = J { iia: DB + 1400832, ..mk(true, 1400832) };
    assert_eq!(g.args().check(Some((DB as u64, 1400832 + top)), None), Ok(()));
    assert_eq!(J { ioa: DB + 0x1000, ..g }.args().check(Some((DB as u64, 1400832 + top)), None), Err(SubmitError::Inval));
    // Fewer levels need less room below.
    let two = J { mm: 1, ..mk(false, 1048576) };
    assert_eq!(two.run(1048576 + top, 1 << 22), Ok(()));
    assert_eq!(J { ioa: DB + 1048576 - 64, ..two }.run(1048576 + top, 1 << 22), Err(SubmitError::Inval));
    // A non-power-of-two chain (600x400 R8): levels below fit what Mesa allocates.
    let j = J { iis: 600, ostride: 25, mm: 9, ioa: DB + 0x20_0000, ..J::new(0, 0, 6, 600, 400) };
    assert_eq!(j.run(0x20_0000 + 640 * 400, 600 * 400), Ok(()));
    assert_eq!(J { ioa: DB, ..j }.run(0x20_0000 + 640 * 400, 600 * 400), Err(SubmitError::Inval));
    // mip generation of a non-power-of-two chain, generous BO below
    let g = J { iis: 0, ostride: 0, mm: 9, dimtw: true, ioa: DB + 0x20_0000, iia: DB + 0x20_0000, ..J::new(0, 6, 6, 600, 400) };
    let g = J { iis: 25, ostride: 25, ..g };
    assert_eq!(g.args().check(Some((DB as u64, 0x20_0000 + 640 * 400)), None), Ok(()));
    assert_eq!(J { ioa: DB + 0x1000, ..g }.args().check(Some((DB as u64, 0x20_0000 + 640 * 400)), None), Err(SubmitError::Inval));
}

/// Independent model of Mesa's `v3d_setup_slices` for a 2D single-layer image of `cpp` bytes per
/// texel: (offset, size) of every level, levels laid out smallest first, level 0 4 KiB aligned.
fn mesa_slices(w0: u64, h0: u64, cpp: u64, levels: u32) -> Vec<(u64, u64)> {
    let (uw, uh) = match cpp { 1 => (8, 8), 2 => (8, 4), 4 => (4, 4), _ => (4, 2) };
    let (ubw, ubh) = (2 * uw, 2 * uh);
    let mn = |v: u64, l: u32| (v >> l).max(1);
    let al = |v: u64, a: u64| (v + a - 1) / a * a;
    let pw = 2 * mn(w0, 1).next_power_of_two();
    let ph = 2 * mn(h0, 1).next_power_of_two();
    let mut sizes = vec![0u64; levels as usize];
    let mut strides = vec![0u64; levels as usize];
    for i in 0..levels {
        let (lw, lh) = if i < 2 { (mn(w0, i), mn(h0, i)) } else { (mn(pw, i), mn(ph, i)) };
        let (lw, lh) = if lw <= uw || lh <= uh { (al(lw, uw), al(lh, uh)) }
            else if lw <= ubw { (al(lw, ubw), al(lh, ubh)) }
            else if lw <= 2 * ubw { (al(lw, 2 * ubw), al(lh, ubh)) }
            else {
                let (lw, lh) = (al(lw, 4 * ubw), al(lh, ubh));
                let hub = lh / ubh; let off = hub % 32;
                let pad = if off == 0 { 0 } else if off < 6 { if hub < 32 { 0 } else { 6 - off } } else if off > 26 { 32 - off } else { 0 };
                (lw, lh + pad * ubh)
            };
        let mut t = lw * lh * cpp;
        if i == 1 && lw > 4 * ubw && lh > 26 * ubh { t = al(t, 4096); }
        sizes[i as usize] = t; strides[i as usize] = lw;
    }
    let mut out = vec![(0, 0); levels as usize];
    let mut off = 0;
    for i in (0..levels as usize).rev() {
        if i == 0 { off = al(off, 4096); }
        out[i] = (off, sizes[i]);
        off += sizes[i];
    }
    out
}

#[test]
fn tfu_nonzero_base_level_never_rejected() {
    // GL path (`v3dX(tfu)`): base level b > 0, IOA = that level's slice, IOS = its size, NUMMM =
    // levels after it, with and without writing the base level (glGenerateMipmap = DIMTW).
    for &(w0, h0, cpp, otype) in &[(1024u64, 1024u64, 4u64, 4u32), (600, 400, 1, 0), (300, 300, 4, 4), (1920, 1080, 4, 4), (511, 257, 2, 2), (33, 1000, 4, 4)] {
        let levels = 64 - w0.max(h0).leading_zeros();
        let sl = mesa_slices(w0, h0, cpp, levels);
        let total = sl[0].0 + sl[0].1;
        for b in 1..levels {
            let (w, h) = ((w0 >> b).max(1), (h0 >> b).max(1));
            for last in b + 1..levels {
                let uw = match cpp { 1 => 8, 2 => 8, _ => 4 };
                let _ = uw;
                for dimtw in [false, true] {
                    // UIF stride (blocks per column) as Mesa allocates the level: only meaningful
                    // for UIF levels; use the generous raster-free bound by picking the exact
                    // number of 2-utile block rows.
                    let uh = match cpp { 1 => 8, 2 => 4, 4 => 4, _ => 2 };
                    let rows = (h + 2 * uh - 1) / (2 * uh);
                    let ioa = DB + sl[b as usize].0 as u32;
                    let j = J { iis: rows as u32, ostride: rows as u32, mm: last - b, dimtw, ioa, iia: SB, ..J::new(otype, 0, 6, w as u32, h as u32) };
                    let j = if dimtw { J { iia: ioa, ..j } } else { j };
                    // Only UIF-sized levels are meaningful here: skip when the stride cannot cover h.
                    if rows * 2 * uh < h { continue; }
                    let dst = (DB as u64, total);
                    let r = j.args().check(Some(dst), if dimtw { None } else { Some((SB as u64, 1 << 26)) });
                    assert_eq!(r, Ok(()), "{w0}x{h0} cpp{cpp} base {b} last {last} dimtw {dimtw}");
                }
            }
        }
    }
}

#[test]
fn tfu_ioa_outside_dst_rejected() {
    let j = J { iis: 16, ostride: 2, ..J::new(4, 0, 6, 16, 16) };
    let sz = 4 * 2 * 256u64;
    for ioa in [0u32, DB - 0x1000, DB + sz as u32, 0x3000_0000, 0xffff_f000] {
        assert_eq!(J { ioa, ..j }.run(sz, 1 << 12), Err(SubmitError::Inval), "ioa {ioa:#x}");
    }
    assert_eq!(j.run(sz, 1 << 12), Ok(()));
}

#[test]
fn csd_args_layout() {
    let mut b = [0u8; SUBMIT_CSD_SIZE];
    for i in 0..7 { le(&mut b, 4 * i, 0x300 + i as u32); }
    le(&mut b, 44, 0xffff_ffff); // padding after coef[4]: ignored
    le(&mut b, 48, 0x1234_5678); le(&mut b, 52, 0x9);
    le(&mut b, 56, 3); le(&mut b, 60, 5); le(&mut b, 64, 6); le(&mut b, 68, 0); le(&mut b, 80, 0);
    let a = CsdArgs::parse(&b);
    assert_eq!(a.cfg, [0x300, 0x301, 0x302, 0x303, 0x304, 0x305, 0x306]);
    assert_eq!((a.bo_handles, a.bo_handle_count, a.in_sync, a.out_sync), (0x9_1234_5678, 3, 5, 6));
    assert!(a.validate().is_ok());
    le(&mut b, 80, 4);
    assert_eq!(CsdArgs::parse(&b).validate(), Err(SubmitError::Inval));
}

#[test]
fn single_queue_sync_plans() {
    let mut nomem = |_p: u64, _b: &mut [u8]| -> bool { false };
    let p = plan_syncs_single(0, 0, 3, 4, &mut nomem).unwrap();
    assert_eq!((p.bin_in.clone(), p.out.clone(), p.multisync), (vec![3], vec![4], false));
    // MULTI_SYNC with wait_stage = CACHE_CLEAN still gates the whole job; legacy fields ignored.
    let mut mem = std::collections::HashMap::<u64, u8>::new();
    let mut put = |a: u64, bytes: &[u8]| for (i, &x) in bytes.iter().enumerate() { mem.insert(a + i as u64, x); };
    let mut ext = [0u8; MULTI_SYNC_SIZE];
    le(&mut ext, 8, EXT_ID_MULTI_SYNC);
    ext[16..24].copy_from_slice(&0x2000u64.to_le_bytes());
    ext[24..32].copy_from_slice(&0x3000u64.to_le_bytes());
    le(&mut ext, 32, 1); le(&mut ext, 36, 1); le(&mut ext, 40, QUEUE_CACHE_CLEAN);
    put(0x1000, &ext);
    let mut s = [0u8; SEM_SIZE]; le(&mut s, 0, 8); put(0x2000, &s);
    le(&mut s, 0, 9); put(0x3000, &s);
    let mut rd = |p: u64, b: &mut [u8]| -> bool {
        for (i, x) in b.iter_mut().enumerate() { match mem.get(&(p + i as u64)) { Some(&v) => *x = v, None => return false } }
        true
    };
    let p = plan_syncs_single(SUBMIT_EXTENSION, 0x1000, 3, 4, &mut rd).unwrap();
    assert_eq!((p.bin_in, p.out, p.multisync), (vec![8], vec![9], true));
    assert_eq!(plan_syncs_single(SUBMIT_EXTENSION, 0x7000, 0, 0, &mut rd), Err(SubmitError::Fault));
}

#[test]
fn tfu_selftest_block_and_check() {
    let r = tfu_selftest_regs(0x40_0000);
    assert_eq!(r.icfg, 29 << 16, "raster in, R32F");
    assert_eq!((r.iia, r.ioa, r.iis, r.ios), (0x40_0000, 0x40_4000, 64, 0x0040_0040));
    assert_eq!(r.ioc, (6 << 12) | (8 << 16), "UIF_NO_XOR, stride 8 UIF blocks");
    let mut bo = vec![0u8; TFU_BO_SIZE];
    tfu_selftest_fill(&mut bo);
    // A plain copy and a reversed copy are both full permutations.
    let src = bo[..0x4000].to_vec();
    assert_eq!(tfu_selftest_check(&src), (4096, 0, 0));
    let mut rev: Vec<u8> = src.chunks_exact(4).rev().flatten().copied().collect();
    assert_eq!(tfu_selftest_check(&rev), (4096, 0, 0));
    let w1 = rev[4..8].to_vec();
    rev[0..4].copy_from_slice(&w1);
    assert_eq!(tfu_selftest_check(&rev), (4095, 1, 0));
    assert_eq!(tfu_selftest_check(&bo[0x4000..]), (0, 0, 4096), "untouched destination");
}

#[test]
fn auto_arm_only_with_mmu_and_not_opted_out() {
    assert!(auto_arm_decision(true, ""));
    assert!(auto_arm_decision(true, "console=ttyAMA10 v3d.selftest=0"));
    assert!(!auto_arm_decision(false, ""));
    assert!(!auto_arm_decision(true, "quiet v3d.arm=0"));
    assert!(auto_arm_decision(true, "v3d.arm=1"));
}

// ── CSD address check (lane v3dmmu) ──────────────────────────────────────────────────────────

fn csd(shader: u32, uniforms: u32) -> CsdArgs {
    let mut a = CsdArgs::default();
    a.cfg[0] = 1 << 16; a.cfg[1] = 1 << 16; a.cfg[2] = 1 << 16;
    a.cfg[5] = shader; a.cfg[6] = uniforms;
    a
}

#[test]
fn csd_check_shader_and_uniforms_inside_listed_bos() {
    let spans = [(0x10000u64, 0x4000u64), (0x20000, 0x1000)];
    assert_eq!(csd(0x10040 | 0x3, 0x20010).check(&spans), Ok(())); // flag bits ignored
    assert_eq!(csd(0x10000, 0).check(&spans), Ok(()), "no uniforms");
    assert_eq!(csd(0x30000, 0).check(&spans), Err(SubmitError::Inval), "shader outside");
    assert_eq!(csd(0x10000, 0x30000).check(&spans), Err(SubmitError::Inval), "uniforms outside");
    assert_eq!(csd(0x10000, 0x20002).check(&spans), Err(SubmitError::Inval), "uniforms misaligned");
    assert_eq!(csd(0x10000, 0).check(&[]), Err(SubmitError::Inval), "no BOs listed");
}

#[test]
fn csd_check_ignores_empty_dispatch() {
    let mut a = CsdArgs::default();
    a.cfg[5] = 0x1234_5000;
    assert_eq!(a.check(&[]), Ok(()));
}

#[test]
fn csd_cpu_chain_tolerates_cpu_extensions() {
    // Mesa's chain for an indirect CSD: MULTI_SYNC -> CPU_INDIRECT_CSD.
    let mut m = HashMap::new();
    let mut e = vec![0u8; 16];
    put32(&mut e, 8, EXT_ID_CPU_FIRST);
    m.insert(0x200u64, e);
    m.insert(0x100, ms(0x200, 0x2000, 0x3000, 1, 2, 5));
    m.insert(0x2000, sems(&[4]));
    m.insert(0x3000, sems(&[8, 9]));
    let p = plan_syncs_csd_cpu(0x100, &mut |x, buf| Mem(m.clone()).read(x, buf)).unwrap();
    assert_eq!((p.bin_in, p.out, p.multisync), (vec![4], vec![8, 9], true));
    // CPU extension first, multisync later
    let mut e = vec![0u8; 16];
    put64(&mut e, 0, 0x100); put32(&mut e, 8, EXT_ID_CPU_LAST);
    m.insert(0x300, e);
    m.insert(0x100, ms(0, 0x2000, 0x3000, 1, 2, 5));
    let p = plan_syncs_csd_cpu(0x300, &mut |x, buf| Mem(m.clone()).read(x, buf)).unwrap();
    assert_eq!(p.out, vec![8, 9]);
    // no chain: nothing
    let p = plan_syncs_csd_cpu(0, &mut |_, _| panic!("no user reads")).unwrap();
    assert!(!p.multisync && p.out.is_empty());
    // the strict walker used by SUBMIT_CL/TFU/CSD still refuses a CPU extension id
    let mut a = ClArgs::default();
    a.flags = SUBMIT_EXTENSION; a.extensions = 0x200; a.rcl_end = 1;
    let mut m2 = HashMap::new();
    let mut e = vec![0u8; 16];
    put32(&mut e, 8, EXT_ID_CPU_FIRST);
    m2.insert(0x200u64, e);
    assert_eq!(plan_syncs(&a, &mut |x, buf| Mem(m2.clone()).read(x, buf)), Err(SubmitError::Inval));
}

#[test]
fn tfu_v71_uint_buffer_fill_from_stride_zero_source() {
    // Captured from the Pi 5 (vkprobe fill): RGBA8UI raster copy, IIS = 0 (one row repeated), IOC
    // stride 0x4000 texels, 16384 x 8; destination BO 4 MiB, source BO 64 KiB.
    let j = J { iis: 0, ostride: 0x4000, ..J::new(101, 0, 0, 0x4000, 8) };
    assert_eq!(j.run(4 << 20, 65536), Ok(()));
    assert_eq!(j.run(0x4000 * 7 * 4 + 0x4000 * 4 - 1, 65536), Err(SubmitError::Inval), "dst 1 byte short");
    assert_eq!(j.run(4 << 20, 65535), Err(SubmitError::Inval), "src 1 byte short");
}

#[test]
fn tfu_mesa26_pi_firefox_jobs_accepted() {
    // Registers captured from Firefox WebGL on the Pi 5 (Mesa 26.3.1), refused before the IFORMAT
    // fix: 2x2 linear-tile -> linear-tile copy, and a 512x512 UIF XOR in-place mip chain (9 levels).
    let small = J { iia: DB + 0x40, ..J::new(29, 3, 3, 2, 2) };
    assert_eq!(small.run(1 << 16, 1 << 16), Ok(()));
    let mip = J { iis: 64, ostride: 64, mm: 9, dimtw: true, ioa: DB + 0x20_0000, iia: DB + 0x20_0000,
                  ..J::new(4, 7, 7, 512, 512) };
    assert_eq!(mip.run(4 << 20, 4 << 20), Ok(()));
    assert_eq!(mip.args().regs.icfg, 0x0384_0000);
    assert_eq!(mip.args().regs.ioc, 0x0040_7091);
}

#[test]
fn v3dmmutest_mip_job_is_accepted_and_its_chain_size_is_right() {
    use crate::v3d::selftest_cl::{TFU_MIP_BELOW, TFU_MIP_DIM as D, TFU_MIP_LEVELS as N};
    use crate::v3d::submit::mesa_chain_range;
    assert_eq!(mesa_chain_range(D as u64, D as u64, 4, 1, N), TFU_MIP_BELOW as u64);
    let (src, dst) = (0x10_0000u64, 0x20_0000u64);
    let a = TfuArgs { regs: crate::v3d::queue::TfuRegs { icfg: 4 << 16, iia: src as u32, iis: D, ioa: dst as u32 + 0x8_0000, ios: D << 16 | D,
                                      ioc: N << 4 | 6 << 12 | (D / 8) << 16, ..Default::default() },
                      bo_handles: [2, 1, 0, 0], ..Default::default() };
    assert!(a.check(Some((dst, 1 << 20)), Some((src, (D * D * 4) as u64))).is_ok());
    // Level 0 at the very start of the BO: the levels below it would leave it.
    let mut b = a;
    b.regs.ioa = dst as u32;
    assert!(b.check(Some((dst, 1 << 20)), Some((src, (D * D * 4) as u64))).is_err());
}
