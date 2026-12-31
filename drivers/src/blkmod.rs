//! Module-side `blkdev`: what a storage module sees as `crate::blkdev`. `register` turns a
//! `&'static dyn BlockDevice` into the kapi descriptor + ops table (`kapi_blk_register`); the
//! kernel wraps it in its own adapter and runs the normal registry path. Included only by
//! modules/{nvme,virtio-blk}.

pub use crate::blockdev::{BlkBuf, BlkErr, BlkReq, BlockDevice};
use kmod_abi::{KBlkDesc, KBlkOps};

type Dev = &'static dyn BlockDevice;

fn dev(ctx: usize) -> &'static Dev { unsafe { &*(ctx as *const Dev) } }

fn code(r: Result<(), BlkErr>) -> i32 {
    match r {
        Ok(()) => 0,
        Err(BlkErr::OutOfRange) => -34,
        Err(BlkErr::BadBuffer) => -22,
        Err(BlkErr::NoDevice) => -19,
        Err(BlkErr::Hung) => -110,
        Err(BlkErr::Unsupported) => -95,
        Err(_) => -5,
    }
}

extern "C" fn read(ctx: usize, lba: u64, buf: *mut u8, nblk: u32) -> i32 {
    let d = dev(ctx);
    let n = nblk as usize * d.sector_size() as usize;
    code(d.read_sectors(lba, unsafe { core::slice::from_raw_parts_mut(buf, n) }))
}
extern "C" fn write(ctx: usize, lba: u64, buf: *mut u8, nblk: u32) -> i32 {
    let d = dev(ctx);
    let n = nblk as usize * d.sector_size() as usize;
    code(d.write_sectors(lba, unsafe { core::slice::from_raw_parts(buf, n) }))
}
extern "C" fn try_write(ctx: usize, lba: u64, buf: *mut u8, nblk: u32) -> i32 {
    let d = dev(ctx);
    let n = nblk as usize * d.sector_size() as usize;
    code(d.try_write_sectors(lba, unsafe { core::slice::from_raw_parts(buf, n) }))
}
extern "C" fn rw_pages(ctx: usize, write: u32, lba: u64, pages: *const u64, npages: u32) -> i32 {
    let p = unsafe { core::slice::from_raw_parts(pages, npages as usize) };
    match dev(ctx).rw_pages(write != 0, lba, p) { None => kmod_abi::KBLK_NOZC, Some(r) => code(r) }
}
extern "C" fn discard(ctx: usize, lba: u64, nblk: u32) -> i32 { code(dev(ctx).discard(lba, nblk)) }
extern "C" fn discard_limits(ctx: usize, out: *mut kmod_abi::KBlkDiscardLimits) -> i32 {
    let Some(l) = dev(ctx).discard_limits() else { return -95 };
    unsafe { *out = kmod_abi::KBlkDiscardLimits { granularity: l.granularity, alignment: l.alignment, max: l.max }; }
    0
}
extern "C" fn flush(ctx: usize) -> i32 { code(dev(ctx).flush()) }
extern "C" fn dma_epoch(ctx: usize) -> u64 { dev(ctx).dma_epoch() }
extern "C" fn start_stop(ctx: usize, op: u32) -> i32 {
    match dev(ctx).start_stop(op as u8) { None => -25, Some(Ok(left)) => left as i32, Some(Err(e)) => code(Err(e)) }
}

extern "C" fn set_access(ctx: usize, op: u32) -> i32 {
    use crate::blockdev::Access;
    let d = dev(ctx);
    let a = match op {
        kmod_abi::KBLK_ACC_QUERY => return d.read_only() as i32,
        kmod_abi::KBLK_ACC_RO => Access::ReadOnly,
        kmod_abi::KBLK_ACC_RW => Access::Writable,
        kmod_abi::KBLK_ACC_BOOT_ROOT => Access::BootRoot,
        _ => return -22,
    };
    if d.set_access(a) { d.read_only() as i32 } else { -95 }
}

static OPS: KBlkOps = KBlkOps {
    size: core::mem::size_of::<KBlkOps>() as u32,
    read, write, try_write: Some(try_write), flush, inflight: None, wait_ns: None, rw_pages: Some(rw_pages),
    dma_epoch: Some(dma_epoch),
    discard: Some(discard),
    discard_limits: Some(discard_limits),
    start_stop: Some(start_stop),
    set_access: Some(set_access),
};

fn put(dst: &mut [u8], s: &str) {
    let n = s.len().min(dst.len() - 1);
    dst[..n].copy_from_slice(&s.as_bytes()[..n]);
}

/// Register `d` with the kernel block layer; returns its registry index.
pub fn register(d: &'static dyn BlockDevice) -> Result<usize, BlkErr> { register_on_usb(d, 0) }

/// [`register`] for a disk on the USB interface `handle` (`KUsbIf::handle`), which becomes its parent in /sys/devices.
pub fn register_on_usb(d: &'static dyn BlockDevice, handle: u64) -> Result<usize, BlkErr> {
    let mut desc = KBlkDesc::zeroed();
    desc.sector_size = d.sector_size();
    desc.nsectors = d.capacity_sectors();
    desc.removable = d.removable() as u8;
    desc.read_only = d.read_only() as u8;
    desc.usb_handle = handle;
    put(&mut desc.class, d.name_class());
    if let Some(n) = d.disk_name() { put(&mut desc.name, n); }
    if d.special() { desc.flags |= kmod_abi::KBLKF_SPECIAL; }
    if d.window_writes() { desc.flags |= kmod_abi::KBLKF_WINDOW; }
    if d.logical_sector_size() == 512 && desc.sector_size != 512 { desc.flags |= kmod_abi::KBLKF_LBS512; }
    let ctx = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(d)) as usize;
    match kmod_kapi::blk::register(&desc, &OPS, ctx) {
        Ok(i) => { CTX.lock().push((i as usize, ctx)); Ok(i as usize) }
        Err(_) => { drop(unsafe { alloc::boxed::Box::from_raw(ctx as *mut Dev) }); Err(BlkErr::Io) }
    }
}

/// `(registry index, ctx)` of the disks that are registered.
static CTX: spin::Mutex<alloc::vec::Vec<(usize, usize)>> = spin::Mutex::new(alloc::vec::Vec::new());

/// Unplug disk `idx`. True: no request is inside its device any more and none will come, so it may be freed. False: one
/// is still there after seconds; the device must stay.
pub fn remove(idx: usize) -> bool {
    if !kmod_kapi::blk::remove(idx as i64) { return false; }
    let mut l = CTX.lock();
    let ctx = l.iter().position(|c| c.0 == idx).map(|i| l.swap_remove(i).1);
    drop(l);
    if let Some(c) = ctx { drop(unsafe { alloc::boxed::Box::from_raw(c as *mut Dev) }); }
    true
}
