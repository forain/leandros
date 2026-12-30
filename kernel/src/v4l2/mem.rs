//! Buffer memory of the m2m queues: one contiguous DRM dumb object per
//! buffer. That makes EXPBUF trivial and exact: the exported dma-buf is the
//! same kind of object PRIME_HANDLE_TO_FD produces, so PRIME_FD_TO_HANDLE,
//! the v3d BO import and the virtio resource paths accept it unchanged.

use super::*;

/// Bytes that `Mem::write_back` has handled: an emulator shows no difference in the memory, so the check of the test
/// codec goes by this count.
pub(crate) static WRITTEN_BACK: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

pub(crate) struct Mem {
    /// DRM object this memory holds its reference on: its own (`own`) or an
    /// imported dma-buf's. No client has a handle on an own one.
    pub obj: u32,
    own: bool,
    pub phys: usize,
    pub order: usize,
    /// Usable bytes: the buddy block of an own buffer, the dma-buf's frames of an import.
    cap: usize,
}

impl Mem {
    /// No memory yet (a DMABUF buffer before its first QBUF, the second plane of a single-plane format).
    pub const fn empty() -> Mem { Mem { obj: 0, own: false, phys: 0, order: 0, cap: 0 } }

    pub fn is_empty(&self) -> bool { self.cap == 0 }

    /// Allocated here, not an imported dma-buf.
    pub fn is_own(&self) -> bool { self.own }

    /// `len` bytes of zeroed contiguous memory (rounded up to a page; the
    /// buddy block behind it is a power of two pages).
    /// The memory lies below the physical address `limit` (a device that cannot reach all of it;
    /// `usize::MAX` = anywhere).
    pub fn alloc_below(len: usize, limit: usize) -> Result<Mem, isize> {
        let pages = len.div_ceil(4096).max(1);
        let (obj, phys, order) = drivers::drm_device_interface::kernel_buf_alloc(pages as u32, limit).ok_or(ENOMEM)?;
        Ok(Mem { obj, own: true, phys, order, cap: 4096usize << order })
    }

    /// Import the dma-buf `fd` of `pid` (V4L2_MEMORY_DMABUF). The frames must be one contiguous run, as
    /// every dma-buf this kernel exports from a dumb or blob object is. The import holds a reference on
    /// the DRM object, so the pages stay valid after the exporter closes its fd and handle.
    pub fn import(pid: u32, fd: i32) -> Result<Mem, isize> {
        if fd < 0 { return Err(-9); }
        let (pages, len, obj) = vfs::dmabuf_backing_of(pid, fd as usize).ok_or(EINVAL)?;
        if pages.windows(2).any(|w| w[1] != w[0] + 4096) { return Err(EINVAL); }
        if !drivers::drm_device_interface::bo_acquire_obj(obj) { return Err(EINVAL); }
        Ok(Mem { obj, own: false, phys: pages[0], order: 0, cap: len.min(pages.len() * 4096) })
    }

    pub fn capacity(&self) -> usize { self.cap }

    /// Never free these pages: a device may still write to them. Takes a reference nobody gives back.
    pub fn pin_forever(&self) {
        if self.obj != 0 { let _ = drivers::drm_device_interface::bo_acquire_obj(self.obj); }
    }

    pub fn bytes(&self, n: usize) -> &mut [u8] {
        let n = n.min(self.cap);
        if n == 0 { return &mut []; }
        unsafe { core::slice::from_raw_parts_mut(mm::phys_to_virt(self.phys) as *mut u8, n) }
    }

    /// The first `n` bytes, just written by the CPU, out of its caches: a display or a GPU that gets the buffer as a
    /// dma-buf reads the RAM and does not see the caches (Pi 5). On x86_64 devices do see them.
    pub fn write_back(&self, n: usize) {
        let b = self.bytes(n);
        #[cfg(target_arch = "aarch64")]
        {
            let (line, end) = (mm::dma_cache::dline(), b.as_ptr() as usize + b.len());
            let mut a = b.as_ptr() as usize & !(line - 1);
            while a < end {
                unsafe { core::arch::asm!("dc civac, {}", in(reg) a, options(nostack, preserves_flags)); }
                a += line;
            }
            unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)); }
        }
        WRITTEN_BACK.fetch_add(b.len(), Ordering::Relaxed);
    }

    /// Frames of `[0, len)` for an mmap, each pinned (+1) for the VMA.
    pub fn pin_frames(&self, len: usize) -> Result<Vec<usize>, isize> {
        if len == 0 || len > self.cap || !self.own { return Err(EINVAL); }
        let frames: Vec<usize> = (0..len.div_ceil(4096)).map(|k| self.phys + k * 4096).collect();
        mm::pageref::inc_many(&frames);
        Ok(frames)
    }

    /// Hand the reference back. A dma-buf fd or a mapping
    /// that still exists keeps the pages alive (DRM refcount / page pins).
    pub fn release(self) {
        if self.obj != 0 { drivers::drm_device_interface::bo_release_exported(self.obj); }
    }
}

/// Export own memory (`obj`, `phys`, `order` of its `Mem`) as a new dma-buf fd of
/// `pid` (what PRIME_HANDLE_TO_FD does for a dumb buffer). `cloexec` = O_CLOEXEC.
pub(crate) fn export_fd(pid: u32, (obj, phys, order): (u32, usize, usize), cloexec: bool) -> Result<i32, isize> {
    static SEQ: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    // The fd's own reference; fails when the queue freed the buffer meanwhile.
    if !drivers::drm_device_interface::bo_acquire_obj(obj) { return Err(EINVAL); }
    let name = alloc::format!("/tmp/dmabuf:v{}", SEQ.fetch_add(1, Ordering::Relaxed));
    let made = vfs::dmabuf_frames(phys, 1 << order).ok_or(-12)
        .and_then(|pages| vfs::dmabuf_fd_new(pid, name.as_bytes(), pages, 4096 << order, obj, cloexec));
    match made {
        Ok(fd) => Ok(fd as i32),
        Err(e) => { drivers::drm_device_interface::bo_release_exported(obj); Err(e as isize) }
    }
}
