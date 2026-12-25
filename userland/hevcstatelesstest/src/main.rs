//! hevcstatelesstest -- drives /dev/video19 (rpi-hevc-dec, V4L2 stateless HEVC) the way an ffmpeg
//! v4l2-request client does: parse a clip with hevcparse, fill the stateless HEVC controls per picture, bind
//! them to a media request with the OUTPUT buffer (Annex-B, frame based), queue the request and compare the
//! Adler-32 of every output frame (visible NV12 samples) with the FFmpeg `framecrc` references of the three
//! hevccore test clips (drivers/src/rpi_hevc/testdata/*.crc).
//!
//!   /bin/hevcstatelesstest [intra|ipp|bpyr|sessions|all]
//!
//! Each clip runs twice: CAPTURE `NV12` (kernel de-SAND) and CAPTURE `NC12` (NV12_COL128, de-SANDed here).
//! On a Pi 5 the V3D reads every frame too and must see the same bytes as the CPU (gpu.rs).
//! Output: `HEVCSTATELESS <clip>/<fmt> PASS|FAIL detail` and `HEVCSTATELESS summary pass=N fail=N skip=N`;
//! exit status = FAIL count. Without /dev/video19 (default builds, QEMU) it prints SKIP and exits 0.
//!
//! Convention under test (see drivers/src/rpi_hevc/stateless.rs): OUTPUT buffer = the picture's slice NALs,
//! each behind a 00 00 01 start code; SLICE_PARAMS.bit_size/8 = start code + NAL bytes and
//! data_byte_offset counts from the start code to the first slice-data byte (emulation prevention included).
//! DPB entries are indexed by hevcparse slot and name their CAPTURE buffer by timestamp = decode serial us.

#![no_std]
#![no_main]
#![feature(c_variadic)]
#![allow(non_camel_case_types, dead_code, static_mut_refs)]

#[path = "../../muslrt/rt.rs"]
mod rt;
mod gpu;

use core::ffi::c_void;
use hevcparse::dpb::NO_SLOT;
use hevcparse::nal::{rbsp_to_escaped, split_annexb, unescape_with_positions};
use hevcparse::{NalEvent, RefMark, Sequencer, SliceType};

type c_int = i32;

extern "C" {
    fn open(path: *const u8, flags: c_int, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn ioctl(fd: c_int, req: usize, ...) -> c_int;
    fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, off: i64) -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> c_int;
    fn write(fd: c_int, buf: *const u8, n: usize) -> isize;
    fn _exit(status: c_int) -> !;
    fn alarm(s: u32) -> u32;
    fn __errno_location() -> *mut c_int;
}

#[panic_handler]
fn panic(_i: &core::panic::PanicInfo) -> ! { unsafe { _exit(134) } }

// ---- uapi ------------------------------------------------------------------------------------
const VIDIOC_QUERYCAP: usize = 0x8068_5600;
const VIDIOC_ENUM_FMT: usize = 0xC040_5602;
const VIDIOC_S_FMT: usize = 0xC0D0_5605;
const VIDIOC_REQBUFS: usize = 0xC014_5608;
const VIDIOC_QUERYBUF: usize = 0xC058_5609;
const VIDIOC_QBUF: usize = 0xC058_560F;
const VIDIOC_EXPBUF: usize = 0xC040_5610;
const VIDIOC_DQBUF: usize = 0xC058_5611;
const VIDIOC_STREAMON: usize = 0x4004_5612;
const VIDIOC_STREAMOFF: usize = 0x4004_5613;
const VIDIOC_S_EXT_CTRLS: usize = 0xC020_5648;
const MEDIA_IOC_DEVICE_INFO: usize = 0xC100_7C00;
const MEDIA_IOC_REQUEST_ALLOC: usize = 0x8004_7C05;
const MEDIA_REQUEST_IOC_QUEUE: usize = 0x7C80;
const MEDIA_REQUEST_IOC_REINIT: usize = 0x7C81;

const T_CAP: u32 = 9;
const T_OUT: u32 = 10;
const FLAG_REQUEST_FD: u32 = 0x80_0000;
const WHICH_REQUEST_VAL: u32 = 0x0F01_0000;

const CID_SPS: u32 = 0x00A4_0A90;
const CID_PPS: u32 = 0x00A4_0A91;
const CID_SLICE_PARAMS: u32 = 0x00A4_0A92;
const CID_DECODE_PARAMS: u32 = 0x00A4_0A94;
const CID_DECODE_MODE: u32 = 0x00A4_0A95;
const CID_START_CODE: u32 = 0x00A4_0A96;

const FOURCC_S265: u32 = u32::from_le_bytes(*b"S265");
const FOURCC_NC12: u32 = u32::from_le_bytes(*b"NC12");
const FOURCC_NV12: u32 = u32::from_le_bytes(*b"NV12");

const SPS_SIZE: usize = 40;
const PPS_SIZE: usize = 64;
const SLICE_SIZE: usize = 280;
const DEC_SIZE: usize = 328;
const NCAP: usize = 17;
const MAX_SLICES: usize = 16;

fn p16(b: &mut [u8], o: usize, v: u32) { b[o..o + 2].copy_from_slice(&(v as u16).to_le_bytes()); }
fn p32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_le_bytes()); }
fn p64(b: &mut [u8], o: usize, v: u64) { b[o..o + 8].copy_from_slice(&v.to_le_bytes()); }
fn g32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }

// ---- output -----------------------------------------------------------------------------------
struct Line { b: [u8; 200], n: usize }
impl Line {
    fn new() -> Line { Line { b: [0; 200], n: 0 } }
    fn s(&mut self, t: &[u8]) -> &mut Line { for &c in t { if self.n < 198 { self.b[self.n] = c; self.n += 1; } } self }
    fn d(&mut self, mut v: u64) -> &mut Line {
        let mut t = [0u8; 20]; let mut i = 20;
        loop { i -= 1; t[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
        self.s(&t[i..])
    }
    fn x(&mut self, v: u32) -> &mut Line {
        let mut t = [0u8; 10]; t[0] = b'0'; t[1] = b'x';
        for i in 0..8 { t[2 + i] = b"0123456789abcdef"[((v >> (28 - 4 * i)) & 15) as usize]; }
        self.s(&t)
    }
    fn flush(&mut self) { self.s(b"\n"); unsafe { write(1, self.b.as_ptr(), self.n); } }
}

static mut PASS: u32 = 0;
static mut FAIL: u32 = 0;
static mut SKIP: u32 = 0;

fn adler32(a0: &mut u32, b0: &mut u32, data: &[u8]) {
    let (mut a, mut b) = (*a0, *b0);
    for &x in data { a = (a + x as u32) % 65521; b = (b + a) % 65521; }
    *a0 = a; *b0 = b;
}

// ---- clips ------------------------------------------------------------------------------------
struct Clip { name: &'static [u8], data: &'static [u8], crc: &'static str }
static CLIPS: [Clip; 3] = [
    Clip { name: b"intra", data: include_bytes!("../../../drivers/src/rpi_hevc/testdata/intra.hevc"), crc: include_str!("../../../drivers/src/rpi_hevc/testdata/intra.crc") },
    Clip { name: b"ipp", data: include_bytes!("../../../drivers/src/rpi_hevc/testdata/ipp.hevc"), crc: include_str!("../../../drivers/src/rpi_hevc/testdata/ipp.crc") },
    Clip { name: b"bpyr", data: include_bytes!("../../../drivers/src/rpi_hevc/testdata/bpyr.hevc"), crc: include_str!("../../../drivers/src/rpi_hevc/testdata/bpyr.crc") },
];

fn expected(crc: &str, out: &mut [u32; 128]) -> usize {
    let mut n = 0;
    for l in crc.lines() {
        if let Some(h) = l.rsplit("0x").next() {
            if let Ok(v) = u32::from_str_radix(h.trim(), 16) { if n < 128 { out[n] = v; n += 1; } }
        }
    }
    n
}

static mut SEQ: Sequencer = Sequencer::new();
static mut SCRATCH: [u8; 65536] = [0; 65536];
static mut UNESC: [u8; 1 << 19] = [0; 1 << 19];
static mut POSBUF: [u32; 1 << 18] = [0; 1 << 18];

// ---- V4L2 plumbing ----------------------------------------------------------------------------
struct Dev { vid: c_int, media: c_int, req: c_int, out_map: *mut u8, out_len: usize, cap_map: [*mut u8; NCAP], cap_len: usize, cap_bpl: u32 }

unsafe fn ioc<T>(fd: c_int, cmd: usize, arg: &mut T) -> c_int { ioctl(fd, cmd, arg as *mut T as usize) }

unsafe fn buf_ioctl(fd: c_int, cmd: usize, ty: u32, idx: u32, flags: u32, ts_us: u64, used: u32, req_fd: i32, planes: &mut [u8; 64]) -> (c_int, [u8; 88]) {
    let mut b = [0u8; 88];
    p32(&mut b, 0, idx);
    p32(&mut b, 4, ty);
    p32(&mut b, 12, flags);
    p64(&mut b, 24, ts_us / 1_000_000);
    p64(&mut b, 32, ts_us % 1_000_000);
    p32(&mut b, 60, 1);
    p64(&mut b, 64, planes.as_mut_ptr() as u64);
    p32(&mut b, 72, 1);
    p32(&mut b, 80, req_fd as u32);
    p32(planes, 0, used);
    let r = ioctl(fd, cmd, b.as_mut_ptr() as usize);
    (r, b)
}

unsafe fn set_ctrls(fd: c_int, req_fd: i32, ctrls: &mut [(u32, &mut [u8])]) -> c_int {
    let mut arr = [0u8; 20 * 6];
    for (i, (id, buf)) in ctrls.iter_mut().enumerate() {
        let o = i * 20;
        p32(&mut arr, o, *id);
        if *id == CID_DECODE_MODE || *id == CID_START_CODE {
            // Plain menu controls carry the value inline (size 0), not a pointer.
            p32(&mut arr, o + 12, g32(buf, 0));
        } else {
            p32(&mut arr, o + 4, buf.len() as u32);
            p64(&mut arr, o + 12, buf.as_mut_ptr() as u64);
        }
    }
    let mut h = [0u8; 32];
    p32(&mut h, 0, if req_fd >= 0 { WHICH_REQUEST_VAL } else { 0 });
    p32(&mut h, 4, ctrls.len() as u32);
    p32(&mut h, 12, req_fd as u32);
    p64(&mut h, 24, arr.as_mut_ptr() as u64);
    ioctl(fd, VIDIOC_S_EXT_CTRLS, h.as_mut_ptr() as usize)
}

unsafe fn s_fmt(fd: c_int, ty: u32, w: u32, h: u32, fourcc: u32) -> (c_int, [u8; 208]) {
    let mut f = [0u8; 208];
    p32(&mut f, 0, ty);
    p32(&mut f, 8, w);
    p32(&mut f, 12, h);
    p32(&mut f, 16, fourcc);
    f[188] = 1;
    let r = ioc(fd, VIDIOC_S_FMT, &mut f);
    (r, f)
}

unsafe fn reqbufs(fd: c_int, ty: u32, n: u32) -> c_int {
    let mut r = [0u8; 20];
    p32(&mut r, 0, n);
    p32(&mut r, 4, ty);
    p32(&mut r, 8, 1);
    let rc = ioc(fd, VIDIOC_REQBUFS, &mut r);
    if rc < 0 { rc } else { g32(&r, 0) as c_int }
}

unsafe fn map_buf(fd: c_int, ty: u32, idx: u32) -> (*mut u8, usize) {
    let mut pl = [0u8; 64];
    let (r, b) = buf_ioctl(fd, VIDIOC_QUERYBUF, ty, idx, 0, 0, 0, 0, &mut pl);
    let _ = b;
    if r < 0 { return (core::ptr::null_mut(), 0); }
    let (len, off) = (g32(&pl, 4) as usize, g32(&pl, 8) as i64);
    let m = mmap(core::ptr::null_mut(), len, 3, 1, fd, off);
    if m as isize == -1 { (core::ptr::null_mut(), 0) } else { (m as *mut u8, len) }
}

// ---- control payloads --------------------------------------------------------------------------
fn fill_sps(seq: &Sequencer, sps_id: u8, b: &mut [u8; SPS_SIZE]) -> bool {
    let Some(s) = seq.ps.sps(sps_id) else { return false };
    *b = [0; SPS_SIZE];
    p16(b, 2, s.width);
    p16(b, 4, s.height);
    b[6] = s.bit_depth_luma - 8;
    b[7] = s.bit_depth_chroma - 8;
    b[8] = s.log2_max_poc_lsb.saturating_sub(4);
    b[12] = s.log2_min_cb - 3;
    b[13] = s.log2_ctb - s.log2_min_cb;
    b[14] = s.log2_min_tb - 2;
    b[15] = s.log2_max_tb - s.log2_min_tb;
    b[16] = s.max_transform_hierarchy_depth_inter;
    b[17] = s.max_transform_hierarchy_depth_intra;
    // As FFmpeg and Linux fill them: wrapping, so a stream without PCM carries 0xff, 0xff, 0xfd here.
    b[18] = s.pcm_bit_depth_luma.wrapping_sub(1);
    b[19] = s.pcm_bit_depth_chroma.wrapping_sub(1);
    b[20] = s.log2_min_pcm_cb.wrapping_sub(3);
    b[21] = s.log2_max_pcm_cb.saturating_sub(s.log2_min_pcm_cb);
    b[24] = s.chroma_format_idc;
    b[25] = s.max_sub_layers_minus1;
    let mut f = 0u64;
    if s.separate_colour_plane { f |= 1; }
    if s.scaling_list_enabled { f |= 2; }
    if s.amp_enabled { f |= 4; }
    if s.pcm_enabled { f |= 0x10; }
    if s.pcm_loop_filter_disabled { f |= 0x20; }
    if s.temporal_mvp_enabled { f |= 0x80; }
    if s.strong_intra_smoothing { f |= 0x100; }
    p64(b, 32, f);
    true
}

fn fill_pps(seq: &Sequencer, pps_id: u8, b: &mut [u8; PPS_SIZE]) -> bool {
    let Some(p) = seq.ps.pps(pps_id) else { return false };
    let Some(s) = seq.ps.sps(p.sps_id) else { return false };
    let Ok(tb) = p.tile_bounds(s) else { return false };
    *b = [0; PPS_SIZE];
    b[4] = p.init_qp_minus26 as i8 as u8;
    b[5] = p.diff_cu_qp_delta_depth as u8;
    b[6] = p.cb_qp_offset as i8 as u8;
    b[7] = p.cr_qp_offset as i8 as u8;
    b[8] = (tb.num_cols - 1) as u8;
    b[9] = (tb.num_rows - 1) as u8;
    for i in 0..tb.num_cols.min(20) { b[10 + i] = (tb.col_bd[i + 1] - tb.col_bd[i]).saturating_sub(1) as u8; }
    for i in 0..tb.num_rows.min(22) { b[30 + i] = (tb.row_bd[i + 1] - tb.row_bd[i]).saturating_sub(1) as u8; }
    b[54] = (p.log2_parallel_merge_level as u8).saturating_sub(2);
    let mut f = 0u64;
    if p.sign_data_hiding { f |= 4; }
    if p.constrained_intra_pred { f |= 0x10; }
    if p.transform_skip_enabled { f |= 0x20; }
    if p.cu_qp_delta_enabled { f |= 0x40; }
    if p.weighted_pred { f |= 0x100; }
    if p.weighted_bipred { f |= 0x200; }
    if p.transquant_bypass_enabled { f |= 0x400; }
    if tb.num_cols > 1 || tb.num_rows > 1 { f |= 0x800; }
    if p.entropy_coding_sync_enabled { f |= 0x1000; }
    if p.loop_filter_across_tiles { f |= 0x2000; }
    p64(b, 56, f);
    true
}

/// One picture's NALs: (nal bytes, header, ref lists).
struct Pending { nals: [&'static [u8]; MAX_SLICES], hdrs: [Option<hevcparse::SliceHeader>; MAX_SLICES], lists: [Option<hevcparse::RefLists>; MAX_SLICES], n: usize }
impl Pending {
    const fn new() -> Pending { Pending { nals: [&[]; MAX_SLICES], hdrs: [None; MAX_SLICES], lists: [None; MAX_SLICES], n: 0 } }
}

struct Run<'a> {
    dev: &'a Dev,
    expect: [u32; 128],
    n_expect: usize,
    out_n: usize,
    ok: u32,
    bad: u32,
    err: bool,
    serial: u64,
    slot_ts: [u64; 17],
    slot_adler: [u32; 17],
    w: u32,
    h: u32,
    fourcc: u32,
    pic_slot: u8,
    pic_poc: i32,
    why: &'static [u8],
    gpu: Option<gpu::Gpu>,
}

impl Run<'_> {
    unsafe fn decode_pending(&mut self, p: &mut Pending, seq: &Sequencer) {
        if p.n == 0 || self.err { p.n = 0; return; }
        let n = p.n;
        p.n = 0;
        let Some(h0) = p.hdrs[0] else { self.err = true; return };
        let pps_id = h0.pps_id;
        let mut sps = [0u8; SPS_SIZE];
        let mut pps = [0u8; PPS_SIZE];
        let sps_id = match seq.ps.pps(pps_id) { Some(x) => x.sps_id, None => { self.err = true; return } };
        if !fill_sps(seq, sps_id, &mut sps) || !fill_pps(seq, pps_id, &mut pps) { self.err = true; self.why = b"param sets"; return; }
        let slot = self.pic_slot as usize;
        // OUTPUT payload and SLICE_PARAMS.
        let mut slices = [0u8; SLICE_SIZE * MAX_SLICES];
        let mut off = 0usize;
        for i in 0..n {
            let nal = p.nals[i];
            let Some(hdr) = p.hdrs[i] else { self.err = true; return };
            let lists = p.lists[i];
            if off + 3 + nal.len() > self.dev.out_len { self.err = true; self.why = b"output buffer too small"; return; }
            let dst = core::slice::from_raw_parts_mut(self.dev.out_map.add(off), 3 + nal.len());
            dst[..3].copy_from_slice(&[0, 0, 1]);
            dst[3..].copy_from_slice(nal);
            let esc = match unescape_with_positions(&nal[2..], &mut UNESC, &mut POSBUF) {
                Ok((_, np)) => 2 + rbsp_to_escaped(&POSBUF[..np.min(POSBUF.len())], hdr.data_offset),
                Err(_) => { self.err = true; return }
            };
            let sl = &mut slices[i * SLICE_SIZE..(i + 1) * SLICE_SIZE];
            p32(sl, 0, ((3 + nal.len()) * 8) as u32);
            p32(sl, 4, (3 + esc) as u32);
            sl[12] = hdr.nal_type as u8;
            sl[13] = hdr.temporal_id as u8 + 1;
            sl[14] = match hdr.slice_type { SliceType::B => 0, SliceType::P => 1, SliceType::I => 2 };
            p32(sl, 16, self.pic_poc as u32);
            sl[20] = hdr.num_ref_idx_active[0].saturating_sub(1) as u8;
            sl[21] = hdr.num_ref_idx_active[1].saturating_sub(1) as u8;
            sl[22] = hdr.collocated_ref_idx as u8;
            sl[23] = 5u8.saturating_sub(hdr.max_num_merge_cand as u8);
            sl[24] = hdr.qp_delta as i8 as u8;
            sl[25] = hdr.cb_qp_offset as i8 as u8;
            sl[26] = hdr.cr_qp_offset as i8 as u8;
            sl[30] = hdr.beta_offset_div2 as i8 as u8;
            sl[31] = hdr.tc_offset_div2 as i8 as u8;
            p32(sl, 36, hdr.slice_segment_address);
            if let Some(lists) = lists {
                for l in 0..2usize {
                    for k in 0..lists.len[l] as usize {
                        let e = lists.list[l][k];
                        if e.slot == NO_SLOT || e.slot >= 16 { self.err = true; self.why = b"missing ref"; return; }
                        sl[40 + 16 * l + k] = e.slot;
                    }
                }
            }
            if let Some(w) = &hdr.pred_weight {
                let ld = w.luma_log2_denom as i32;
                sl[76 + 192] = w.luma_log2_denom as u8;
                sl[76 + 193] = (w.chroma_log2_denom as i32 - ld) as i8 as u8;
                for l in 0..2 { for k in 0..16 {
                    sl[76 + 96 * l + k] = (w.luma_weight[l][k] as i32 - (1 << ld)) as i8 as u8;
                    sl[76 + 96 * l + 16 + k] = w.luma_offset[l][k] as i8 as u8;
                    for c in 0..2 {
                        sl[76 + 96 * l + 32 + 2 * k + c] = (w.chroma_weight[l][k][c] as i32 - (1 << w.chroma_log2_denom)) as i8 as u8;
                        sl[76 + 96 * l + 64 + 2 * k + c] = w.chroma_offset[l][k][c] as i8 as u8;
                    }
                } }
            }
            let mut f = 0u64;
            if hdr.sao_luma { f |= 1; }
            if hdr.sao_chroma { f |= 2; }
            if hdr.temporal_mvp_enabled { f |= 4; }
            if hdr.mvd_l1_zero { f |= 8; }
            if hdr.cabac_init { f |= 0x10; }
            if hdr.collocated_from_l0 { f |= 0x20; }
            if hdr.deblocking_filter_disabled { f |= 0x80; }
            if hdr.loop_filter_across_slices { f |= 0x100; }
            if hdr.dependent_slice_segment { f |= 0x200; }
            p64(sl, 272, f);
            off += 3 + nal.len();
        }
        // DECODE_PARAMS: dpb[i] = hevcparse slot i.
        let mut dec = [0u8; DEC_SIZE];
        p32(&mut dec, 0, self.pic_poc as u32);
        let mut top = 0usize;
        for (i, f) in seq.dpb.frames().iter().enumerate().take(16) {
            if !f.in_use || f.is_current || i == slot { continue; }
            let e = 64 + 16 * i;
            p64(&mut dec, e, self.slot_ts[i] * 1000);
            dec[e + 8] = matches!(f.mark, RefMark::LongTerm) as u8;
            p32(&mut dec, e + 12, f.poc as u32);
            top = i + 1;
        }
        dec[8] = top as u8;
        let nt = h0.nal_type;
        let mut df = 0u64;
        if (16..=23).contains(&nt) { df |= 1; }
        if nt == 19 || nt == 20 { df |= 2; }
        p64(&mut dec, 320, df);
        // Request: controls + OUTPUT buffer.
        let rfd = self.dev.req;
        let mut ctl: [(u32, &mut [u8]); 4] = [(CID_SPS, &mut sps[..]), (CID_PPS, &mut pps[..]), (CID_SLICE_PARAMS, &mut slices[..SLICE_SIZE * n]), (CID_DECODE_PARAMS, &mut dec[..])];
        if set_ctrls(self.dev.vid, rfd, &mut ctl) < 0 { self.err = true; self.why = b"S_EXT_CTRLS(request)"; return; }
        self.serial += 1;
        let ts = self.serial;
        let mut pl = [0u8; 64];
        let (r, _) = buf_ioctl(self.dev.vid, VIDIOC_QBUF, T_CAP, slot as u32, 0, 0, 0, 0, &mut pl);
        if r < 0 { self.err = true; self.why = b"QBUF capture"; return; }
        let mut pl = [0u8; 64];
        let (r, _) = buf_ioctl(self.dev.vid, VIDIOC_QBUF, T_OUT, 0, FLAG_REQUEST_FD, ts, off as u32, rfd, &mut pl);
        if r < 0 { self.err = true; self.why = b"QBUF output(request)"; return; }
        if ioctl(rfd, MEDIA_REQUEST_IOC_QUEUE, 0usize) < 0 { self.err = true; self.why = b"REQUEST_IOC_QUEUE"; return; }
        let mut pl = [0u8; 64];
        let (r, b) = buf_ioctl(self.dev.vid, VIDIOC_DQBUF, T_CAP, 0, 0, 0, 0, 0, &mut pl);
        if r < 0 { self.err = true; self.why = b"DQBUF capture"; return; }
        let cflags = g32(&b, 12);
        let mut pl = [0u8; 64];
        let (r2, _) = buf_ioctl(self.dev.vid, VIDIOC_DQBUF, T_OUT, 0, 0, 0, 0, 0, &mut pl);
        if r2 < 0 { self.err = true; self.why = b"DQBUF output"; return; }
        if ioctl(rfd, MEDIA_REQUEST_IOC_REINIT, 0usize) < 0 { self.err = true; self.why = b"REQUEST_IOC_REINIT"; return; }
        if cflags & 0x40 != 0 { self.err = true; self.why = b"capture ERROR flag"; return; }
        if g32(&b, 0) as usize != slot { self.err = true; self.why = b"capture index"; return; }
        self.slot_ts[slot] = ts;
        if let Some(g) = self.gpu.as_mut() {
            if let Err(e) = g.check(slot, self.dev.cap_map[slot]) { self.err = true; self.why = e; return; }
        }
        self.slot_adler[slot] = self.frame_adler(slot);
    }

    /// Adler-32 over the visible NV12 samples of CAPTURE buffer `slot` (de-SANDs NC12 here).
    unsafe fn frame_adler(&self, slot: usize) -> u32 {
        let (w, h) = (self.w as usize, self.h as usize);
        let base = self.dev.cap_map[slot];
        let (mut a, mut b) = (0u32, 0u32);
        let bpl = self.dev.cap_bpl as usize;
        if self.fourcc == FOURCC_NV12 {
            let buf = core::slice::from_raw_parts(base, self.dev.cap_len);
            for r in 0..h { adler32(&mut a, &mut b, &buf[r * bpl..r * bpl + w]); }
            for r in 0..h / 2 { adler32(&mut a, &mut b, &buf[(h + r) * bpl..(h + r) * bpl + w]); }
        } else {
            // NC12 (rpi-ffmpeg SAND128_COL_HEIGHT): `bytesperline` is the rows between two columns (luma rows
            // then half as many chroma rows); the chroma plane starts `height * 128` bytes into a column, and
            // the reported height is the luma rows of a column.
            let buf = core::slice::from_raw_parts(base, self.dev.cap_len);
            let hh = bpl * 2 / 3;
            let bpl = bpl * 128;
            let mut row = [0u8; 4096];
            for r in 0..h {
                for x in 0..w { row[x] = buf[(x / 128) * bpl + r * 128 + x % 128]; }
                adler32(&mut a, &mut b, &row[..w]);
            }
            for r in 0..h / 2 {
                for x in 0..w { row[x] = buf[(x / 128) * bpl + (hh + r) * 128 + x % 128]; }
                adler32(&mut a, &mut b, &row[..w]);
            }
        }
        (b << 16) | a
    }

    unsafe fn emit(&mut self, slot: usize, poc: i32) {
        let a = self.slot_adler[slot];
        let exp = if self.out_n < self.n_expect { Some(self.expect[self.out_n]) } else { None };
        if exp == Some(a) { self.ok += 1 } else {
            self.bad += 1;
            Line::new().s(b"  frame ").d(self.out_n as u64).s(b" poc=").d(poc as u32 as u64).s(b" adler=").x(a).s(b" exp=").x(exp.unwrap_or(0)).s(b" MISMATCH").flush();
        }
        self.out_n += 1;
    }
}


// ---- one clip ----------------------------------------------------------------------------------
unsafe fn test_name(clip: &Clip, fourcc: u32) -> Line {
    let mut l = Line::new();
    l.s(b"HEVCSTATELESS ").s(clip.name).s(if fourcc == FOURCC_NV12 { b"/NV12 " } else { b"/NC12 " });
    l
}

unsafe fn verdict(clip: &Clip, fourcc: u32, ok: bool, detail: &[u8], n: u64) -> bool {
    let mut l = test_name(clip, fourcc);
    l.s(if ok { b"PASS " } else { b"FAIL " }).s(detail);
    if n != 0 { l.s(b" frames=").d(n); }
    l.flush();
    if ok { PASS += 1 } else { FAIL += 1 }
    ok
}

unsafe fn run_clip(vid: c_int, media: c_int, clip: &Clip, fourcc: u32) -> bool {
    let seq = &mut SEQ;
    seq.reset();
    // Prescan for the stream size.
    let (mut w, mut h) = (0u32, 0u32);
    for nal in split_annexb(clip.data) {
        if nal.len() > 2 && (nal[0] >> 1) & 0x3f == 33 {
            let _ = seq.feed(nal, &mut SCRATCH);
            if let Some(s) = seq.ps.sps(0) { w = s.width; h = s.height; }
            break;
        }
    }
    if w == 0 || w > 4096 { return verdict(clip, fourcc, false, b"no SPS in clip", 0); }
    seq.reset();
    // Formats and queues.
    let (r, _) = s_fmt(vid, T_OUT, w, h, FOURCC_S265);
    if r < 0 { return verdict(clip, fourcc, false, b"S_FMT output", 0); }
    let (r, f) = s_fmt(vid, T_CAP, w, h, fourcc);
    if r < 0 || g32(&f, 16) != fourcc { return verdict(clip, fourcc, false, b"S_FMT capture", 0); }
    let cap_bpl = g32(&f, 32);
    let mut mode = 1u32.to_le_bytes();
    let mut sc = 1u32.to_le_bytes();
    let mut ctl: [(u32, &mut [u8]); 2] = [(CID_DECODE_MODE, &mut mode[..]), (CID_START_CODE, &mut sc[..])];
    if set_ctrls(vid, -1, &mut ctl) < 0 { return verdict(clip, fourcc, false, b"S_EXT_CTRLS decode mode/start code", 0); }
    if reqbufs(vid, T_OUT, 1) < 1 || reqbufs(vid, T_CAP, NCAP as u32) < NCAP as i32 { return verdict(clip, fourcc, false, b"REQBUFS", 0); }
    let mut dev = Dev { vid, media, req: -1, out_map: core::ptr::null_mut(), out_len: 0, cap_map: [core::ptr::null_mut(); NCAP], cap_len: 0, cap_bpl };
    let (m, l) = map_buf(vid, T_OUT, 0);
    if m.is_null() { return verdict(clip, fourcc, false, b"mmap output", 0); }
    dev.out_map = m; dev.out_len = l;
    for i in 0..NCAP {
        let (m, l) = map_buf(vid, T_CAP, i as u32);
        if m.is_null() { return verdict(clip, fourcc, false, b"mmap capture", 0); }
        dev.cap_map[i] = m; dev.cap_len = l;
    }
    let mut fd = -1i32;
    if ioctl(media, MEDIA_IOC_REQUEST_ALLOC, &mut fd as *mut i32 as usize) < 0 || fd < 0 { return verdict(clip, fourcc, false, b"MEDIA_IOC_REQUEST_ALLOC", 0); }
    dev.req = fd;
    let mut t = T_OUT;
    if ioctl(vid, VIDIOC_STREAMON, &mut t as *mut u32 as usize) < 0 { return verdict(clip, fourcc, false, b"STREAMON output", 0); }
    t = T_CAP;
    if ioctl(vid, VIDIOC_STREAMON, &mut t as *mut u32 as usize) < 0 { return verdict(clip, fourcc, false, b"STREAMON capture", 0); }
    let mut run = Run { dev: &dev, expect: [0; 128], n_expect: 0, out_n: 0, ok: 0, bad: 0, err: false, serial: 0,
        slot_ts: [0; 17], slot_adler: [0; 17], w, h, fourcc, pic_slot: 0, pic_poc: 0, why: b"", gpu: None };
    let gfd = gpu::Gpu::open();
    if let Some(gfd) = gfd {
        match gpu::Gpu::new(gfd, vid, dev.cap_len) { Ok(g) => run.gpu = Some(g), Err(e) => { run.err = true; run.why = e; } }
    }
    run.n_expect = expected(clip.crc, &mut run.expect);
    let mut pend = Pending::new();
    for nal in split_annexb(clip.data) {
        let is_first = nal.len() > 2 && (nal[0] >> 1) & 0x3f < 32 && nal[2] & 0x80 != 0;
        if is_first { run.decode_pending(&mut pend, seq); }
        match seq.feed(nal, &mut SCRATCH) {
            Ok(NalEvent::Slice(ev)) => {
                if let Some(s) = ev.start { run.pic_slot = s.slot; run.pic_poc = s.poc; }
                if pend.n < MAX_SLICES {
                    // The NAL lives in static clip data, so the borrow is 'static.
                    pend.nals[pend.n] = core::mem::transmute::<&[u8], &'static [u8]>(nal);
                    pend.hdrs[pend.n] = Some(ev.hdr);
                    pend.lists[pend.n] = Some(ev.lists);
                    pend.n += 1;
                }
            }
            Ok(_) => {}
            Err(_) => { run.err = true; run.why = b"hevcparse error"; }
        }
        while let Some(o) = seq.dpb.pop_output() { if run.err { break } run.emit(o.slot as usize, o.poc); }
    }
    run.decode_pending(&mut pend, seq);
    let _ = seq.finish();
    while let Some(o) = seq.dpb.pop_output() { if run.err { break } run.emit(o.slot as usize, o.poc); }
    let (ok, bad, err, why, outn, nexp) = (run.ok, run.bad, run.err, run.why, run.out_n, run.n_expect);
    // Export one capture buffer as a dma-buf (EXPBUF) before tearing down.
    let mut eb = [0u8; 64];
    p32(&mut eb, 0, T_CAP);
    p32(&mut eb, 4, 0);
    p32(&mut eb, 12, 0x8_0002);
    let ex = ioc(vid, VIDIOC_EXPBUF, &mut eb);
    // The exported dma-buf must show the same bytes as the V4L2 mmap of that buffer (rpi-ffmpeg reads frames
    // through the dma-buf mapping).
    let mut dmabuf_same = true;
    if ex >= 0 {
        let dfd = g32(&eb, 16) as c_int;
        let dm = mmap(core::ptr::null_mut(), run.dev.cap_len, 1, 1, dfd, 0) as *mut u8;
        if dm.is_null() || dm as isize == -1 { dmabuf_same = false; }
        else {
            let v = run.dev.cap_map[0];
            dmabuf_same = (0..run.dev.cap_len).all(|i| *dm.add(i) == *v.add(i));
        }
        close(dfd);
    }
    let (mut gpu_frames, mut gpu_stale) = (0, 0);
    if let Some(g) = run.gpu.as_mut() { gpu_frames = g.frames; gpu_stale = g.stale; g.release(); }
    if let Some(f) = gfd { close(f); }
    let mut t = T_CAP;
    ioctl(vid, VIDIOC_STREAMOFF, &mut t as *mut u32 as usize);
    t = T_OUT;
    ioctl(vid, VIDIOC_STREAMOFF, &mut t as *mut u32 as usize);
    reqbufs(vid, T_CAP, 0);
    reqbufs(vid, T_OUT, 0);
    close(dev.req);
    if err { return verdict(clip, fourcc, false, why, ok as u64); }
    if bad != 0 || outn != nexp || ok as usize != nexp { return verdict(clip, fourcc, false, b"adler mismatch or frame count", ok as u64); }
    if ex < 0 { return verdict(clip, fourcc, false, b"EXPBUF", ok as u64); }
    if !dmabuf_same { return verdict(clip, fourcc, false, b"EXPBUF dma-buf mapping differs from the V4L2 mmap", ok as u64); }
    if gpu_stale != 0 { return verdict(clip, fourcc, false, b"the GPU sees stale lines in the frames", ok as u64); }
    if gpu_frames != 0 { return verdict(clip, fourcc, true, b"adler32 == FFmpeg framecrc, the GPU sees the same", ok as u64); }
    verdict(clip, fourcc, true, b"adler32 == FFmpeg framecrc", ok as u64)
}

/// The stateful node takes eight decoders at once and says EBUSY to one more, until one is closed.
unsafe fn stateful_sessions() {
    const N: usize = 8;
    let path = b"/dev/video20\0".as_ptr();
    let mut fds = [-1 as c_int; N];
    for f in fds.iter_mut() { *f = open(path, 2); }
    let all = fds.iter().all(|f| *f >= 0);
    let over = open(path, 2);
    let busy = over < 0 && *__errno_location() == 16;
    if over >= 0 { close(over); }
    if fds[0] >= 0 { close(fds[0]); }
    fds[0] = open(path, 2);
    let again = fds[0] >= 0;
    for f in fds { if f >= 0 { close(f); } }
    let ok = all && busy && again;
    if ok { PASS += 1 } else { FAIL += 1 }
    Line::new().s(b"HEVCSTATELESS stateful_sessions ").s(if ok { b"PASS" } else { b"FAIL" }).s(b" eight=").d(all as u64).s(b" ninth_busy=").d(busy as u64).s(b" reopen=").d(again as u64).flush();
}

fn eq(a: *const u8, b: &[u8]) -> bool { (0..b.len()).all(|i| unsafe { *a.add(i) } == b[i]) && unsafe { *a.add(b.len()) } == 0 }

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    alarm(240);
    let which: *const u8 = if argc > 1 { *argv.add(1) } else { b"all\0".as_ptr() };
    let summary = |code: i32| -> i32 {
        Line::new().s(b"HEVCSTATELESS summary pass=").d(PASS as u64).s(b" fail=").d(FAIL as u64).s(b" skip=").d(SKIP as u64).flush();
        code
    };
    let vid = open(b"/dev/video19\0".as_ptr(), 2);
    if vid < 0 {
        SKIP += 1;
        Line::new().s(b"HEVCSTATELESS open SKIP no /dev/video19 (kernel without CONFIG_RPI_HEVC or not a Pi 5)").flush();
        return summary(0);
    }
    let media = open(b"/dev/media2\0".as_ptr(), 2);
    let mut cap = [0u8; 104];
    let ok = ioc(vid, VIDIOC_QUERYCAP, &mut cap) == 0 && eq(cap.as_ptr(), b"rpi-hevc-dec") && g32(&cap, 84) & 0x0400_4000 == 0x0400_4000;
    if media < 0 || !ok {
        FAIL += 1;
        Line::new().s(b"HEVCSTATELESS querycap FAIL driver/card/caps or /dev/media2").flush();
        return summary(1);
    }
    let mut mi = [0u8; 256];
    if ioc(media, MEDIA_IOC_DEVICE_INFO, &mut mi) < 0 || !eq(mi.as_ptr(), b"rpi-hevc-dec") {
        FAIL += 1;
        Line::new().s(b"HEVCSTATELESS media_info FAIL").flush();
        return summary(1);
    }
    PASS += 1;
    Line::new().s(b"HEVCSTATELESS querycap PASS rpi-hevc-dec video19 media2").flush();
    for clip in CLIPS.iter() {
        if !(eq(which, b"all") || eq(which, clip.name)) { continue; }
        for fourcc in [FOURCC_NV12, FOURCC_NC12] { run_clip(vid, media, clip, fourcc); }
    }
    if eq(which, b"all") || eq(which, b"sessions") { stateful_sessions(); }
    close(vid);
    close(media);
    summary(FAIL as i32)
}
