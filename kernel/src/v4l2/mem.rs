//! Buffer memory of the m2m queues: one contiguous DRM dumb object per
//! buffer. That makes EXPBUF trivial and exact: the exported dma-buf is the
//! same kind of object PRIME_HANDLE_TO_FD produces, so PRIME_FD_TO_HANDLE,
//! the v3d BO import and the virtio resource paths accept it unchanged.

use super::*;

pub(crate) struct Mem {
    /// Own DRM dumb object of an MMAP buffer; 0 for imported memory.
    pub handle: u32,
    pub phys: usize,
    pub order: usize,
    /// Usable bytes: the buddy block of an own buffer, the dma-buf's frames of an import.
    cap: usize,
    /// DRM object whose reference an imported dma-buf keeps (0 = not an import).
    obj: u32,
}

impl Mem {
    /// No memory yet (a DMABUF buffer before its first QBUF, the second plane of a single-plane format).
    pub const fn empty() -> Mem { Mem { handle: 0, phys: 0, order: 0, cap: 0, obj: 0 } }

    pub fn is_empty(&self) -> bool { self.cap == 0 }

    /// `len` bytes of zeroed contiguous memory (rounded up to a page; the
    /// buddy block behind it is a power of two pages).
    /// The memory lies below the physical address `limit` (a device that cannot reach all of it;
    /// `usize::MAX` = anywhere).
    pub fn alloc_below(len: usize, limit: usize) -> Result<Mem, isize> {
        let pages = len.div_ceil(4096).max(1);
        let d = drivers::drm_device_interface::DrmDumbBuffer::create_below(4096, pages as u32, 8, 0, limit).map_err(|_| ENOMEM)?;
        match drivers::drm_device_interface::dumb_buffer_phys_order(d.handle) {
            Some((phys, order)) => Ok(Mem { handle: d.handle, phys, order, cap: 4096usize << order, obj: 0 }),
            None => { drivers::drm_device_interface::dumb_free_handle(d.handle); Err(ENOMEM) }
        }
    }

    /// Import the dma-buf `fd` of `pid` (V4L2_MEMORY_DMABUF). The frames must be one contiguous run, as
    /// every dma-buf this kernel exports from a dumb or blob object is. The import holds a reference on
    /// the DRM object, so the pages stay valid after the exporter closes its fd and handle.
    pub fn import(pid: u32, fd: i32) -> Result<Mem, isize> {
        if fd < 0 { return Err(-9); }
        let (pages, len) = vfs::dmabuf_backing_of(pid, fd as usize).ok_or(EINVAL)?;
        if pages.windows(2).any(|w| w[1] != w[0] + 4096) { return Err(EINVAL); }
        let obj = vfs::dmabuf_obj_of(pid, fd as usize).ok_or(EINVAL)?;
        if !drivers::drm_device_interface::bo_acquire_obj(obj) { return Err(EINVAL); }
        Ok(Mem { handle: 0, phys: pages[0], order: 0, cap: len.min(pages.len() * 4096), obj })
    }

    pub fn capacity(&self) -> usize { self.cap }

    /// Never free these pages: a device may still write to them. Takes a reference nobody gives back.
    pub fn pin_forever(&self) {
        if self.handle != 0 { let _ = drivers::drm_device_interface::prime_export_acquire(self.handle, 0); }
        if self.obj != 0 { let _ = drivers::drm_device_interface::bo_acquire_obj(self.obj); }
    }

    pub fn bytes(&self, n: usize) -> &mut [u8] {
        let n = n.min(self.cap);
        if n == 0 { return &mut []; }
        unsafe { core::slice::from_raw_parts_mut(mm::phys_to_virt(self.phys) as *mut u8, n) }
    }

    /// Frames of `[0, len)` for an mmap, each pinned (+1) for the VMA.
    pub fn pin_frames(&self, len: usize) -> Result<Vec<usize>, isize> {
        if len == 0 || len > self.cap || self.handle == 0 { return Err(EINVAL); }
        let frames: Vec<usize> = (0..len.div_ceil(4096)).map(|k| self.phys + k * 4096).collect();
        mm::pageref::inc_many(&frames);
        Ok(frames)
    }

    /// Retire the gem handle (own memory) or hand the import's reference back. A dma-buf fd or a mapping
    /// that still exists keeps the pages alive (DRM refcount / page pins).
    pub fn release(self) {
        if self.handle != 0 { drivers::drm_device_interface::dumb_free_handle(self.handle); }
        if self.obj != 0 { drivers::drm_device_interface::bo_release_exported(self.obj); }
    }
}

/// Export the dumb object `handle` as a new dma-buf fd of `pid` (what
/// PRIME_HANDLE_TO_FD does for a dumb buffer). `cloexec` = O_CLOEXEC.
pub(crate) fn export_fd(pid: u32, handle: u32, cloexec: bool) -> Result<i32, isize> {
    static SEQ: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    let Some(backing) = drivers::drm_device_interface::prime_export_acquire(handle, 0) else { return Err(EINVAL) };
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let name = alloc::format!("/tmp/dmabuf:v{}\0", n);
    let open_msg = make_vfs_msg(vfs::VFS_OPEN, &[
        name.as_ptr() as u64,
        0x042 | 0x200 | if cloexec { 0x8_0000 } else { 0 },
        0o600u64,
    ]);
    let newfd = vfs_reply_val(&vfs::handle(&open_msg, pid));
    if newfd < 0 {
        drivers::drm_device_interface::bo_release_exported(backing.obj);
        return Err(newfd);
    }
    let vpid = sched::tgid_of(pid);
    let n_pages = if backing.pages != 0 { backing.pages } else { 1usize << backing.order };
    if !vfs::install_dmabuf_vmo(vpid, newfd as usize, backing.phys, n_pages, backing.len, backing.obj, handle) {
        let _ = vfs::handle(&make_vfs_msg(vfs::VFS_CLOSE, &[newfd as u64]), pid);
        let _ = vfs::handle(&make_vfs_msg(vfs::VFS_UNLINK, &[name.as_ptr() as u64]), pid);
        drivers::drm_device_interface::bo_release_exported(backing.obj);
        return Err(ENOMEM);
    }
    let _ = vfs::handle(&make_vfs_msg(vfs::VFS_UNLINK, &[name.as_ptr() as u64]), pid);
    Ok(newfd as i32)
}
