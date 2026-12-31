//! Block-device class (kmod W2-3): `kapi_blk_register` wraps a module's ops table in a
//! `BlockDevice` adapter and puts it through the same registry path as a built-in disk (partition
//! scan, `add_disk`); the boot-log partition is re-searched for a disk that shows up late.

use super::*;
use core::sync::atomic::Ordering;
use drivers::blockdev::{Access, BlkErr, BlockDevice};
use kmod_abi::{KBlkDesc, KBlkOps};

struct ModDisk {
    ops: KBlkOps,
    ctx: usize,
    ss: u32,
    nsectors: u64,
    removable: bool,
    /// What the driver said last (`KBlkOps::set_access`), else what the descriptor said.
    read_only: core::sync::atomic::AtomicBool,
    class: &'static str,
    name: Option<&'static str>,
    /// `kmod_abi::KBLKF_*`.
    flags: u32,
    gate: Option<alloc::sync::Arc<crate::kmod::gate::Gate>>,
    /// `BlockDevice::sys_parent`, vendor and model of a disk on USB; empty for others.
    place: (String, String, String),
}

fn cstr(b: &[u8]) -> &[u8] { &b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())] }

fn keep_str(b: &[u8]) -> Option<&'static str> {
    let s = core::str::from_utf8(cstr(b)).ok()?;
    if s.is_empty() { None } else { drivers::blkdev::intern_name(s) }
}

fn err(r: i32) -> Result<(), BlkErr> {
    match r {
        0 => Ok(()),
        -34 => Err(BlkErr::OutOfRange),
        -22 => Err(BlkErr::BadBuffer),
        -19 => Err(BlkErr::NoDevice),
        -110 => Err(BlkErr::Hung),
        -95 => Err(BlkErr::Unsupported),
        _ => Err(BlkErr::Io),
    }
}

impl ModDisk {
    /// Run module code under the Upper gate of its generation (a closed gate: the device is gone).
    fn up(&self, f: impl FnOnce() -> i32) -> i32 {
        match &self.gate {
            None => f(),
            Some(g) => g.call(crate::kmod::gate::Class::Upper, f).unwrap_or(-19),
        }
    }
    /// `KBlkOps::set_access`: is the disk read-only now? `None`: no such operation, refused, or the module has gone.
    fn access(&self, op: u32) -> Option<bool> {
        let f = self.ops.set_access?;
        let r = self.up(|| f(self.ctx, op));
        if r < 0 { return None; }
        self.read_only.store(r != 0, Ordering::Release);
        Some(r != 0)
    }
    fn io(&self, f: kmod_abi::blk::KBlkIo, lba: u64, p: *mut u8, len: usize) -> Result<(), BlkErr> {
        if len == 0 || len % self.ss as usize != 0 { return Err(BlkErr::BadBuffer); }
        err(self.up(|| f(self.ctx, lba, p, (len / self.ss as usize) as u32)))
    }
}

impl BlockDevice for ModDisk {
    fn sector_size(&self) -> u32 { self.ss }
    fn capacity_sectors(&self) -> u64 { self.nsectors }
    fn read_sectors(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlkErr> { self.io(self.ops.read, lba, buf.as_mut_ptr(), buf.len()) }
    fn write_sectors(&self, lba: u64, buf: &[u8]) -> Result<(), BlkErr> { self.io(self.ops.write, lba, buf.as_ptr() as *mut u8, buf.len()) }
    fn try_write_sectors(&self, lba: u64, buf: &[u8]) -> Result<(), BlkErr> {
        self.io(self.ops.try_write.unwrap_or(self.ops.write), lba, buf.as_ptr() as *mut u8, buf.len())
    }
    fn rw_pages(&self, write: bool, lba: u64, pages: &[u64]) -> Option<Result<(), BlkErr>> {
        let f = self.ops.rw_pages?;
        match self.up(|| f(self.ctx, write as u32, lba, pages.as_ptr(), pages.len() as u32)) {
            kmod_abi::KBLK_NOZC => None,
            r => Some(err(r)),
        }
    }
    fn dma_epoch(&self) -> u64 {
        let Some(f) = self.ops.dma_epoch else { return 0 };
        match &self.gate {
            None => f(self.ctx),
            // A closed gate says nothing about the controller: 0 keeps the pages pinned.
            Some(g) => g.call(crate::kmod::gate::Class::Upper, || f(self.ctx)).unwrap_or(0),
        }
    }
    fn flush(&self) -> Result<(), BlkErr> { err(self.up(|| (self.ops.flush)(self.ctx))) }
    fn start_stop(&self, op: u8) -> Option<Result<bool, BlkErr>> {
        let f = self.ops.start_stop?;
        match self.up(|| f(self.ctx, op as u32)) {
            -25 => None,
            r if r >= 0 => Some(Ok(r != 0)),
            r => Some(err(r).map(|()| false)),
        }
    }
    fn sys_parent(&self) -> &str { &self.place.0 }
    fn product(&self) -> (&str, &str) { (&self.place.1, &self.place.2) }
    fn discard(&self, lba: u64, nsect: u32) -> Result<(), BlkErr> {
        let f = self.ops.discard.ok_or(BlkErr::Unsupported)?;
        err(self.up(|| f(self.ctx, lba, nsect)))
    }
    fn discard_limits(&self) -> Option<drivers::blockdev::DiscardLimits> {
        self.ops.discard?;
        let f = self.ops.discard_limits?;
        let mut l = kmod_abi::KBlkDiscardLimits::default();
        if self.up(|| f(self.ctx, &mut l)) != 0 { return None; }
        Some(drivers::blockdev::DiscardLimits { granularity: l.granularity, alignment: l.alignment, max: l.max })
    }
    fn removable(&self) -> bool { self.removable }
    fn name_class(&self) -> &'static str { self.class }
    // Asked each time: a driver's flag may cover several disks (NVMe: every namespace of the controller).
    fn read_only(&self) -> bool {
        match self.access(kmod_abi::KBLK_ACC_QUERY) { Some(ro) => ro, None => self.read_only.load(Ordering::Acquire) }
    }
    fn set_access(&self, a: Access) -> bool {
        self.access(match a {
            Access::ReadOnly => kmod_abi::KBLK_ACC_RO,
            Access::Writable => kmod_abi::KBLK_ACC_RW,
            Access::BootRoot => kmod_abi::KBLK_ACC_BOOT_ROOT,
        }).is_some()
    }
    fn disk_name(&self) -> Option<&'static str> { self.name }
    fn window_writes(&self) -> bool { self.flags & kmod_abi::KBLKF_WINDOW != 0 }
    fn special(&self) -> bool { self.flags & kmod_abi::KBLKF_SPECIAL != 0 }
    fn logical_sector_size(&self) -> u32 { if self.flags & kmod_abi::KBLKF_LBS512 != 0 { 512 } else { self.ss } }
}

/// Held while an NVMe disk is registered and the boot-root rule is applied to it.
static BOOT_ROOT_RULE: sched::ksync::KMutex<()> = sched::ksync::KMutex::new(());

/// Wait until the boot-root rule has been applied to every disk that can be found now: a mount of the root in between would
/// see it read-only.
pub fn boot_root_rule_done() { drop(BOOT_ROOT_RULE.lock()); }

/// Register a disk. Returns its registry index, or a negative errno.
#[no_mangle]
pub extern "C" fn kapi_blk_register(owner: KmodId, desc: *const KBlkDesc, ops: *const KBlkOps, ctx: usize) -> i64 {
    if desc.is_null() || ops.is_null() { return -22; }
    let dsize = unsafe { (*desc).size as usize };
    if dsize < kmod_abi::KBLK_DESC_V0_SIZE || unsafe { (*ops).size as usize } < kmod_abi::KBLK_OPS_V0_SIZE { return -22; }
    // A descriptor from before `usb_handle` is shorter: copy what the module has, the rest is 0.
    let d = {
        let mut d = KBlkDesc::zeroed();
        unsafe { core::ptr::copy_nonoverlapping(desc as *const u8, &mut d as *mut KBlkDesc as *mut u8, dsize.min(core::mem::size_of::<KBlkDesc>())); }
        d
    };
    // A table from before `rw_pages` is shorter: read the rest of it only when `size` says it is there.
    // Copy only the `size` bytes the module's (older, shorter) table has; the fields it lacks are None.
    let o = {
        let n = unsafe { (*ops).size as usize }.min(core::mem::size_of::<KBlkOps>());
        let mut m = core::mem::MaybeUninit::<KBlkOps>::zeroed();
        unsafe { core::ptr::copy_nonoverlapping(ops as *const u8, m.as_mut_ptr() as *mut u8, n); }
        // All-zero is a valid `None` for every optional field; the required fn pointers lie within
        // the V0 prefix checked above.
        unsafe { m.assume_init() }
    };
    let Some(class) = keep_str(&d.class) else { return -22 };
    let owner = crate::kmod::gate::owner(owner);
    let Some(gate) = crate::kmod::gate::get(owner) else {
        crate::kmod::log(&alloc::format!("[kmod] blk register refused: owner {} has no gate (-19)\n", owner.0));
        return -19;
    };
    let gate = Some(gate);
    let md = alloc::sync::Arc::new(ModDisk {
        ops: o, ctx, ss: d.sector_size, nsectors: d.nsectors, removable: d.removable != 0,
        read_only: (d.read_only != 0).into(), class, name: keep_str(&d.name), flags: d.flags, gate,
        place: if d.usb_handle == 0 { Default::default() } else { super::usbfn::disk_place(d.usb_handle).unwrap_or_default() },
    });
    let rule = (class == "nvme").then(|| BOOT_ROOT_RULE.lock());
    let r = drivers::blkdev::register_plugged(md);
    // As for the built-in driver at boot (`init`).
    if let (Some(_), Ok(idx)) = (&rule, &r) { drivers::blkdev::boot_root_access(*idx, crate::boot_cmdline(), crate::boot_disk()); }
    drop(rule);
    match r {
        Ok(idx) => {
            crate::kmod::registry::note_registration(owner, RegKind::BLK, idx as u64);
            crate::kmod::log(&alloc::format!("[kmod] blk registered idx {} owner {}\n", idx, owner.0));
            crate::klog::on_disk_registered();
            idx as i64
        }
        Err(e) => {
            crate::kmod::log(&alloc::format!("[kmod] blk register failed: {:?} ({} sectors) owner {}\n", e, d.nsectors, owner.0));
            -5
        }
    }
}

/// How long `kapi_blk_remove` waits for the requests inside the module.
const REMOVE_WAIT_MS: u64 = 5000;

/// Unplug a disk registered through `kapi_blk_register` (its index names no other disk, I/O fails). 0: no request is
/// inside the module's functions for it any more and none will come, `ctx` may be freed. 1: one is still there.
#[no_mangle]
pub extern "C" fn kapi_blk_remove(idx: i64) -> i32 {
    if idx < 0 { return -22; }
    !drivers::blkdev::remove_disk_sync(idx as usize, REMOVE_WAIT_MS).1 as i32
}

#[no_mangle]
pub extern "C" fn kapi_preempt_disabled() -> bool { sched::preempt_disabled() }

#[no_mangle]
pub extern "C" fn kapi_cpu_id() -> usize { drivers::kenv::ipi::cpu_id() }

#[no_mangle]
pub extern "C" fn kapi_kick_cpus(mask: u64) { drivers::kenv::ipi::kick_cpus(mask) }

#[no_mangle]
pub extern "C" fn kapi_preempt_enable_no_resched() { sched::preempt_enable_no_resched() }

/// Start a fresh soft-lockup section (a CPU that halts waiting on a device is idle, not locked up).
#[no_mangle]
pub extern "C" fn kapi_softlockup_touch() { sched::softlockup_touch() }
