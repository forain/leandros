//! The types the V4L2 glue in the kernel shares with the HEVC hardware core (CONFIG_RPI_HEVC `=y` or `=m`).
//! Plain data and the DMA buffer: compiled into the kernel under `rpi-hevc-api`, and into the module
//! (`modules/rpi-hevc`) from this same file, so both sides agree on the layout. Services come from
//! `kenv::hevc`.
use super::job::RpiCmd;
use super::sizing;
use crate::kenv::hevc::{dcache_clean_inval, mm};

pub const SPS_SIZE: usize = 40;
pub const PPS_SIZE: usize = 64;
pub const SLICE_SIZE: usize = 280;
pub const SCALING_SIZE: usize = 1000;
pub const DECODE_SIZE: usize = 328;

pub enum Out<'a> {
    /// `NV12_COL128` / `NV12_10_COL128`: the SAND frame as is (`sand::frame_bytes` / `sand30::frame_bytes`).
    Col128(&'a mut [u8]),
    /// Linear NV12: luma at 0 with `bpl`, interleaved chroma at `uv_off`.
    Nv12 { dst: &'a mut [u8], bpl: usize, uv_off: usize },
}

/// Memory behind one CAPTURE buffer (`phys` 0 = none or not contiguous).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CapBuf { pub phys: usize, pub cap: usize }

/// One request's worth of input.
pub struct FrameIn<'a> {
    /// OUTPUT buffer payload: slice NALs, each behind its Annex-B start code.
    pub src: &'a [u8],
    pub sps: &'a [u8],
    pub pps: &'a [u8],
    /// `SLICE_PARAMS` array payload (N x `SLICE_SIZE`).
    pub slices: &'a [u8],
    pub scaling: Option<&'a [u8]>,
    pub dec: &'a [u8],
    /// CAPTURE buffer to decode into, and the timestamp (ns) of every CAPTURE buffer's frame by index.
    pub cap_idx: usize,
    pub cap_ts: &'a [u64],
    /// The CAPTURE format is `NV12_10_COL128` (10-bit samples); a stream of the other depth is refused.
    pub sand30: bool,
    /// Memory of the CAPTURE buffers by index, when the decoder may write `NV12_COL128` frames straight into
    /// them and read references from them. Empty: it decodes into frames of its own and copies.
    pub cap_bufs: &'a [CapBuf],
    /// Set when the hardware may still write to CAPTURE memory after a failure: it must never be freed.
    pub keep: &'a core::sync::atomic::AtomicBool,
}

pub type SerrorCheck = fn() -> Option<u64>;

/// A physically contiguous, kernel-mapped (cacheable) buffer from the buddy allocator.
/// `len` is the usable size (page multiple); behind it sits a guard region (at least 64 KiB,
/// filled with a pattern) that the decoder must never touch: `guard_ok` checks it.
pub struct DmaBuf {
    pub phys: usize,
    pub va: usize,
    pub order: usize,
    pub len: usize,
    pub guard: usize,
    pub name: &'static str,
}

impl DmaBuf {
    /// Zeroed buffer of at least `len` bytes below `limit` (physical), guarded.
    pub fn alloc(len: usize, limit: usize) -> Option<DmaBuf> { Self::alloc_named(len, limit, "buf") }

    pub fn alloc_named(len: usize, limit: usize, name: &'static str) -> Option<DmaBuf> {
        let len = sizing::align_up(len.max(1), 4096);
        let pages = (len + sizing::GUARD_MIN) / 4096;
        let order = pages.next_power_of_two().trailing_zeros() as usize;
        let phys = mm::buddy::alloc_below(order, limit)?;
        let va = mm::phys_to_virt(phys);
        let guard = sizing::guard_len(4096usize << order, len);
        unsafe {
            core::ptr::write_bytes(va as *mut u8, 0, len);
            sizing::fill_guard(core::slice::from_raw_parts_mut((va + len) as *mut u8, guard));
        }
        let b = DmaBuf { phys, va, order, len, guard, name };
        dcache_clean_inval(va, len + guard);
        Some(b)
    }
    /// Clean+invalidate the usable part (CPU wrote it / CPU will read hardware output).
    pub fn flush(&self) { dcache_clean_inval(self.va, self.len); }
    /// True while the guard region still holds its pattern (reads memory, not the cache).
    pub fn guard_ok(&self) -> bool {
        if self.guard == 0 { return true; }
        dcache_clean_inval(self.va + self.len, self.guard);
        sizing::guard_intact(unsafe { core::slice::from_raw_parts((self.va + self.len) as *const u8, self.guard) })
    }
    pub fn free(self) { mm::buddy::free(self.phys, self.order); }
    pub fn bytes(&self) -> &[u8] { unsafe { core::slice::from_raw_parts(self.va as *const u8, self.len) } }
    pub fn bytes_mut(&mut self) -> &mut [u8] { unsafe { core::slice::from_raw_parts_mut(self.va as *mut u8, self.len) } }
}

#[derive(Debug)]
pub enum RunError {
    Phase1Timeout(u32),
    Phase1Status(u32, u32, u32),
    /// Phase 1 ran out of PU and/or coefficient space (the per-row stride limit): grow
    /// the buffer(s) with `sizing::next_size` and run again, as Linux does.
    Exhausted { pu: bool, coeff: bool },
    Phase2Timeout(u32),
    /// Phase (1 or 2) and its status register: a timeout, after which the job ended late. It counts as failed, the hardware is
    /// idle and its buffers can be used again.
    TimedOut(u8, u32),
    Serror(u64),
    /// A guard region was overwritten (the buffer name); the decoder is disabled until reboot.
    Overrun(&'static str),
    /// The decoder was disabled by an earlier overrun or a timeout it was not reset after.
    Disabled,
    /// A buffer the hardware would use is missing or too small.
    BadBuffer,
}

/// Mapped decoder block.
pub struct Core {
    pub hevc: usize,
    pub intc: usize,
    /// Completion by interrupt (SPI 98) with the caller asleep; false = polled.
    pub irq: bool,
    /// Sleep between register polls instead of spinning (production, task context).
    pub sleepy: bool,
}

/// One picture's buffers (all bus addresses = physical, see the IOMMU note in the lane report).
pub struct PicBufs<'a> {
    pub cmds: &'a DmaBuf,
    pub pu: &'a DmaBuf,
    pub coeff: &'a DmaBuf,
    pub out_y: u64,
    pub out_c: u64,
    pub luma_stride: u32,
    pub chroma_stride: u32,
    /// (luma, chroma) bus addresses per DPB slot index (16 entries; unused ones = current frame).
    pub refs: [(u64, u64); 16],
    pub mv_base: u64,
    pub col_base: u64,
    pub colmv_stride: u32,
    /// Other hardware-written buffers (current frame, its MV buffer): guard-checked after each phase.
    pub extra: &'a [&'a DmaBuf],
    /// Bytes at `out_y` that the hardware writes and no `DmaBuf` above covers (a CAPTURE buffer it decodes into); 0 = none.
    pub direct_len: usize,
    /// Bytes of the guard pattern right behind them; 0 = none.
    pub direct_guard: usize,
}

/// Copy the command list into a DMA buffer (cleaned for the hardware).
pub fn upload_cmds(buf: &mut DmaBuf, cmds: &[RpiCmd]) -> bool {
    let bytes = cmds.len() * core::mem::size_of::<RpiCmd>();
    if bytes > buf.len { return false; }
    let dst = buf.va as *mut RpiCmd;
    for (i, c) in cmds.iter().enumerate() { unsafe { dst.add(i).write(*c); } }
    buf.flush();
    true
}
