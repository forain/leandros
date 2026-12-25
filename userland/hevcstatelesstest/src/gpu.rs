//! What the GPU sees of a decoded frame. The V3D's texture formatting unit reads memory without the CPU caches, so a frame
//! the kernel left in them shows stale lines there while every CPU mapping looks right. Each CAPTURE buffer is imported into
//! the V3D; right after its DQBUF the TFU copies it, then it copies what the CPU reads from the same buffer (written through
//! the uncached mapping of a V3D buffer). Both copies have the same layout and must have the same bytes.

use super::*;

const SUBMIT_TFU: usize = 0x4058_6446;
const WAIT_BO: usize = 0xC010_6441;
const CREATE_BO: usize = 0xC010_6442;
const MMAP_BO: usize = 0xC010_6443;
const GET_PARAM: usize = 0xC010_6444;
const GET_BO_OFFSET: usize = 0xC008_6445;
const PRIME_FD_TO_HANDLE: usize = 0xC00C_642E;
const GEM_CLOSE: usize = 0x4008_6409;

/// The image the TFU gets: RGBA8, 32 texels (128 bytes) in a row, so rows of 128 bytes cover the buffer without a gap.
const ROW: usize = 128;
const MAX_ROWS: usize = 4096;
/// The TFU reads up to 64 bytes past its source (Mesa's V3D_TFU_READAHEAD_SIZE); they must be mapped for the GPU, too.
const READAHEAD: usize = 64;

#[derive(Clone, Copy)]
struct Bo { handle: u32, va: u32, map: *mut u8 }

pub struct Gpu { fd: c_int, caps: [(u32, u32); NCAP], reference: Bo, seen: Bo, want: Bo, len: usize, pub frames: u32, pub stale: u32 }

unsafe fn close_handle(fd: c_int, h: u32) { if h != 0 { let mut a = [h, 0u32]; ioc(fd, GEM_CLOSE, &mut a); } }

unsafe fn create(fd: c_int, len: usize) -> Option<Bo> {
    let mut c = [(len + READAHEAD) as u32, 0, 0, 0]; // size, flags, handle, offset
    if ioc(fd, CREATE_BO, &mut c) < 0 { return None; }
    let mut m = [c[2] as u64, 0u64]; // handle and flags, offset
    if ioc(fd, MMAP_BO, &mut m) < 0 { close_handle(fd, c[2]); return None; }
    let p = mmap(core::ptr::null_mut(), len, 3, 1, fd, m[1] as i64);
    if p as isize == -1 { close_handle(fd, c[2]); return None; }
    Some(Bo { handle: c[2], va: c[3], map: p as *mut u8 })
}

impl Gpu {
    /// None: there is no real V3D here (the frames are then checked by the CPU only).
    pub unsafe fn open() -> Option<c_int> {
        let fd = open(b"/dev/dri/renderD128\0".as_ptr(), 2);
        if fd < 0 { return None; }
        let mut p = [7u64, 0u64]; // SUPPORTS_TFU
        if ioc(fd, GET_PARAM, &mut p) < 0 || p[1] != 1 { close(fd); return None; }
        Some(fd)
    }

    pub unsafe fn new(fd: c_int, vid: c_int, cap_len: usize) -> Result<Gpu, &'static [u8]> {
        let len = (cap_len / ROW).min(MAX_ROWS) / 8 * 8 * ROW;
        if len == 0 { return Err(b"GPU: capture buffer too small"); }
        let none = Bo { handle: 0, va: 0, map: core::ptr::null_mut() };
        let mut g = Gpu { fd, caps: [(0, 0); NCAP], reference: none, seen: none, want: none, len, frames: 0, stale: 0 };
        for i in 0..NCAP {
            let mut eb = [0u8; 64];
            p32(&mut eb, 0, T_CAP);
            p32(&mut eb, 4, i as u32);
            p32(&mut eb, 12, 0x8_0002);
            if ioc(vid, VIDIOC_EXPBUF, &mut eb) < 0 { g.release(); return Err(b"GPU: EXPBUF"); }
            let dfd = g32(&eb, 16);
            let mut pr = [0u32, 0, dfd]; // handle, flags, fd
            let r = ioc(fd, PRIME_FD_TO_HANDLE, &mut pr);
            close(dfd as c_int);
            if r < 0 { g.release(); return Err(b"GPU: import of a capture buffer"); }
            g.caps[i].0 = pr[0];
            let mut o = [pr[0], 0u32];
            if ioc(fd, GET_BO_OFFSET, &mut o) < 0 { g.release(); return Err(b"GPU: address of a capture buffer"); }
            g.caps[i].1 = o[1];
        }
        for k in 0..3 {
            let Some(b) = create(fd, len) else { g.release(); return Err(b"GPU: CREATE_BO") };
            match k { 0 => g.reference = b, 1 => g.seen = b, _ => g.want = b }
        }
        Ok(g)
    }

    unsafe fn copy(&self, src: (u32, u32), dst: &Bo) -> bool {
        let rows = (self.len / ROW) as u32;
        let mut t = [0u32; 22]; // struct drm_v3d_submit_tfu
        t[0] = 4 << 16; // icfg: RGBA8, raster input
        t[1] = src.1; // iia
        t[2] = (ROW / 4) as u32; // iis: texels per row
        t[5] = dst.va; // ioa
        t[6] = rows << 16 | (ROW / 4) as u32; // ios
        t[11] = dst.handle;
        t[12] = src.0;
        t[20] = 6 << 12 | (rows / 8) << 16; // ioc: UIF, 8-row blocks per column
        if ioc(self.fd, SUBMIT_TFU, &mut t) < 0 { return false; }
        let mut w = [dst.handle as u64, 5_000_000_000u64];
        ioc(self.fd, WAIT_BO, &mut w) >= 0
    }

    /// To be called before the CPU reads the frame in `slot`; `cpu` is its V4L2 mapping.
    pub unsafe fn check(&mut self, slot: usize, cpu: *const u8) -> Result<(), &'static [u8]> {
        for i in (0..self.len).step_by(8) {
            (self.seen.map.add(i) as *mut u64).write_volatile(0);
            (self.want.map.add(i) as *mut u64).write_volatile(0);
        }
        if !self.copy(self.caps[slot], &self.seen) { return Err(b"GPU: copy of the frame"); }
        let mut sum = 0u64;
        for i in (0..self.len).step_by(4) {
            let v = (cpu.add(i) as *const u32).read_volatile();
            (self.reference.map.add(i) as *mut u32).write_volatile(v);
            sum = sum.wrapping_add(v as u64);
        }
        let r = (self.reference.handle, self.reference.va);
        if !self.copy(r, &self.want) { return Err(b"GPU: copy of the reference"); }
        let mut stale = 0u32;
        for i in (0..self.len).step_by(4) {
            let w = (self.want.map.add(i) as *const u32).read_volatile();
            sum = sum.wrapping_sub(w as u64);
            stale += ((self.seen.map.add(i) as *const u32).read_volatile() != w) as u32;
        }
        // The copy moves texels and changes none: another sum means that the TFU did not do what this test takes for granted.
        if sum != 0 { return Err(b"GPU: the reference copy is not a copy"); }
        self.frames += 1;
        self.stale += stale;
        if stale != 0 {
            Line::new().s(b"  gpu: buffer ").d(slot as u64).s(b" stale words=").d(stale as u64).s(b" of ").d(self.len as u64 / 4).flush();
        }
        Ok(())
    }

    /// Gives back all but the file descriptor.
    pub unsafe fn release(&mut self) {
        for c in self.caps.iter_mut() { close_handle(self.fd, c.0); c.0 = 0; }
        for b in [self.reference, self.seen, self.want] {
            if !b.map.is_null() { munmap(b.map as *mut c_void, self.len); }
            close_handle(self.fd, b.handle);
        }
    }
}
