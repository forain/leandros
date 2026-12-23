//! USB mass storage (bulk-only + SCSI) as a loadable module. The SCSI/BOT layer is the SAME source
//! as the built-in (`drivers/usb/src/msc`); the transport is the kapi bulk pipe. Bound by the
//! `usb * * 08 06 50` alias through the class registry; disks go through `kapi_blk_register`
//! (with the interface's handle, for their place in /sys; unplug drains the in-flight request and `kapi_blk_remove`s the disk). The built-in
//! driver's latency knobs, IoWindow and iostat counters are not carried over: the module sleeps.
#![no_std]

extern crate alloc;

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use kmod_abi::KUsbIf;
use kmod_kapi::blk::env::sched::ksync::KMutex;
use kmod_kapi::usb as kusb;

macro_rules! usb_log { ($($a:tt)*) => { kmod_rt::kinfo!($($a)*) } }
pub(crate) use usb_log;

mod platform {
    pub fn now_ns() -> u64 { kmod_kapi::sched::monotonic_ns() }
}

#[path = "../../../drivers/usb/src/transport.rs"]
mod transport;
#[path = "../../../drivers/usb/src/msc/mod.rs"]
#[allow(dead_code, unused_imports)] // shared source: the kernel build checks it
mod msc;
#[path = "../../../drivers/src/blockdev.rs"]
#[allow(dead_code)] // shared source: the kernel build checks it
mod blockdev;
#[path = "../../../drivers/src/blkmod.rs"]
#[allow(dead_code, unused_imports)] // shared source: the kernel build checks it
mod blkdev;

use blockdev::{BlkErr, BlockDevice};
use msc::{MscErr, ScsiDisk};
use transport::{BulkTransport, UsbErr};

const PROBE_READY_MS: u32 = 3000;

/// The bulk-only transport over a kapi pipe.
struct KBulk { pipe: u64, iface: u8 }

fn uerr(e: i32) -> UsbErr {
    match e { -32 => UsbErr::Stall, -110 => UsbErr::Timeout, -75 => UsbErr::Babble, -19 => UsbErr::Disconnected, _ => UsbErr::Other(5) }
}

impl KBulk {
    fn xfer(&self, op: u32, arg: u64, buf: *mut u8, len: usize, ms: u32) -> Result<usize, UsbErr> {
        kusb::bulk(self.pipe, op, arg, buf, len, ms as u64 * 1_000_000).map_err(uerr)
    }
}

impl BulkTransport for KBulk {
    fn bulk_out(&mut self, data: &[u8], ms: u32) -> Result<usize, UsbErr> {
        self.xfer(kusb::BULK_OUT, 0, data.as_ptr() as *mut u8, data.len(), ms)
    }
    fn bulk_in(&mut self, buf: &mut [u8], ms: u32) -> Result<usize, UsbErr> {
        self.xfer(kusb::BULK_IN, 0, buf.as_mut_ptr(), buf.len(), ms)
    }
    fn class_control_out(&mut self, request: u8, value: u16, index: u16, data: &[u8]) -> Result<(), UsbErr> {
        let arg = request as u64 | (value as u64) << 8 | (index as u64) << 24;
        self.xfer(kusb::BULK_CTL_OUT, arg, data.as_ptr() as *mut u8, data.len(), 5000).map(|_| ())
    }
    fn class_control_in(&mut self, request: u8, value: u16, index: u16, buf: &mut [u8]) -> Result<usize, UsbErr> {
        let arg = request as u64 | (value as u64) << 8 | (index as u64) << 24;
        self.xfer(kusb::BULK_CTL_IN, arg, buf.as_mut_ptr(), buf.len(), 5000)
    }
    fn clear_halt_in(&mut self) -> Result<(), UsbErr> { self.xfer(kusb::BULK_CLEAR_IN, 0, core::ptr::null_mut(), 0, 5000).map(|_| ()) }
    fn clear_halt_out(&mut self) -> Result<(), UsbErr> { self.xfer(kusb::BULK_CLEAR_OUT, 0, core::ptr::null_mut(), 0, 5000).map(|_| ()) }
    fn interface_number(&self) -> u8 { self.iface }
}

struct UsbDisk {
    disk: KMutex<ScsiDisk<KBulk>>,
    sector_size: u32,
    sectors: u64,
    read_only: bool,
    removable: bool,
    gone: AtomicBool,
    blk_idx: AtomicUsize,
    handle: u64,
    pipe: u64,
    /// UNMAP geometry (`usb-storage.discard=1` and the device announces it), and that the device refused it since.
    unmap: Option<blockdev::DiscardLimits>,
    no_unmap: AtomicBool,
}

static DISKS: spin::Mutex<Vec<&'static UsbDisk>> = spin::Mutex::new(Vec::new());

fn map_err(e: MscErr) -> BlkErr { match e { MscErr::InvalidArg => BlkErr::OutOfRange, _ => BlkErr::Io } }

impl UsbDisk {
    fn alive(&self) -> Result<(), BlkErr> {
        if self.gone.load(Ordering::Acquire) { Err(BlkErr::NoDevice) } else { Ok(()) }
    }
}

impl BlockDevice for UsbDisk {
    fn sector_size(&self) -> u32 { self.sector_size }
    fn capacity_sectors(&self) -> u64 { self.sectors }
    fn read_sectors(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlkErr> {
        self.alive()?;
        if buf.is_empty() || buf.len() % self.sector_size as usize != 0 { return Err(BlkErr::BadBuffer); }
        let mut g = self.disk.lock();
        self.alive()?;
        g.read_sectors(lba, buf).map_err(map_err)
    }
    fn write_sectors(&self, lba: u64, buf: &[u8]) -> Result<(), BlkErr> {
        self.alive()?;
        if buf.is_empty() || buf.len() % self.sector_size as usize != 0 { return Err(BlkErr::BadBuffer); }
        if self.read_only { return Err(BlkErr::Io); }
        let mut g = self.disk.lock();
        self.alive()?;
        g.write_sectors(lba, buf).map_err(map_err)
    }
    fn try_write_sectors(&self, lba: u64, buf: &[u8]) -> Result<(), BlkErr> {
        self.alive()?;
        if self.read_only || buf.is_empty() || buf.len() % self.sector_size as usize != 0 { return Err(BlkErr::Io); }
        match self.disk.try_lock() {
            Some(mut g) => g.write_sectors(lba, buf).map_err(map_err),
            None => Err(BlkErr::Io),
        }
    }
    fn flush(&self) -> Result<(), BlkErr> {
        self.alive()?;
        let mut g = self.disk.lock();
        self.alive()?;
        if !g.has_volatile_cache() { return Ok(()); }
        let r = g.flush().map_err(map_err);
        let refused = !g.has_volatile_cache();
        drop(g);
        if refused {
            kmod_rt::kinfo!("[USB-MSC] disk (slot handle {}): SYNCHRONIZE CACHE not usable; assuming drive cache: write through. \
                Data the device itself still caches is lost if it loses power", self.handle);
        }
        r
    }
    fn discard_limits(&self) -> Option<blockdev::DiscardLimits> {
        self.unmap.filter(|_| !self.read_only && !self.no_unmap.load(Ordering::Acquire))
    }
    fn discard(&self, lba: u64, nsect: u32) -> Result<(), BlkErr> {
        self.alive()?;
        if self.discard_limits().is_none() { return Err(BlkErr::Unsupported); }
        let mut g = self.disk.lock();
        self.alive()?;
        let r = g.unmap_blocks(lba, nsect);
        drop(g);
        match r {
            Ok(true) => Ok(()),
            Ok(false) => {
                if !self.no_unmap.swap(true, Ordering::AcqRel) {
                    kmod_rt::kinfo!("[USB-MSC] disk (slot handle {}): the device refused UNMAP; discard is off", self.handle);
                }
                Err(BlkErr::Unsupported)
            }
            Err(e) => Err(map_err(e)),
        }
    }
    fn start_stop(&self, op: u8) -> Option<Result<bool, BlkErr>> {
        if let Err(e) = self.alive() { return Some(Err(e)); }
        let mut g = self.disk.lock();
        if let Err(e) = self.alive() { return Some(Err(e)); }
        Some(g.start_stop(op).map_err(map_err))
    }
    fn removable(&self) -> bool { self.removable }
    fn name_class(&self) -> &'static str { "sd" }
    fn read_only(&self) -> bool { self.read_only }
}

fn delay_ms(ms: u32) {
    if kmod_kapi::blk::env::sched::preempt_disabled() { return; }
    kmod_kapi::blk::env::sleep_until(kmod_kapi::sched::monotonic_ns().saturating_add(ms as u64 * 1_000_000));
}

extern "C" fn probe(intf: *const KUsbIf, _ctx: usize) -> i32 {
    let i = unsafe { &*intf };
    let pipe = match kusb::bulk_open(i.handle, i.iface) {
        Ok(p) => p,
        Err(e) => { kmod_rt::kerr!("[USB-MSC] slot {} interface {}: bulk open failed ({})", i.slot, i.iface, e); return -5; }
    };
    let mut disk = ScsiDisk::new(KBulk { pipe, iface: i.iface }, delay_ms);
    disk.set_atomic_probe(|| !kmod_kapi::blk::env::sched::irqctx::can_sleep());
    disk.set_ready_timeout_ms(PROBE_READY_MS);
    disk.set_ids(i.vid, i.pid);
    disk.set_want_unmap(kmod_kapi::blk::env::cmdline_opt("usb-storage.discard").map_or(false, |v| v != 0));
    if let Err(e) = disk.init() {
        kmod_rt::kerr!("[USB-MSC] slot {}: no usable LUN ({:?})", i.slot, e);
        kusb::bulk_close(pipe);
        return -19;
    }
    let removable = disk.removable();
    let unmap = disk.unmap().map(|u| blockdev::DiscardLimits { granularity: u.granularity, alignment: u.alignment, max: u.max });
    let (ss, sectors, ro, lun) = (disk.sector_size(), disk.capacity_sectors(), disk.read_only(), disk.lun());
    kmod_rt::kinfo!("[USB-MSC] interface {} LUN {}: {} x {}-byte sectors{}", i.iface, lun, sectors, ss,
                    if ro { ", write-protected" } else { "" });
    let dev: &'static UsbDisk = Box::leak(Box::new(UsbDisk {
        disk: KMutex::new(disk), sector_size: ss, sectors, read_only: ro, removable,
        gone: AtomicBool::new(false), blk_idx: AtomicUsize::new(usize::MAX), handle: i.handle, pipe,
        unmap, no_unmap: AtomicBool::new(false),
    }));
    match blkdev::register_on_usb(dev, i.handle) {
        Ok(idx) => {
            dev.blk_idx.store(idx, Ordering::Release);
            // Listed last: `detach` takes a disk from the list and may free it.
            DISKS.lock().push(dev);
            0
        }
        Err(e) => {
            kmod_rt::kerr!("[USB-MSC] block registration failed: {:?}", e);
            dev.gone.store(true, Ordering::Release);
            kusb::bulk_close(pipe);
            // Never registered, never listed: nobody else has it.
            drop(unsafe { Box::from_raw(dev as *const UsbDisk as *mut UsbDisk) });
            -5
        }
    }
}

/// The device is gone: fail the disk, wait for the request on the wire (it sees the disconnect and
/// fails), drop the block entry, close the pipe.
extern "C" fn detach(handle: u64, _ctx: usize) {
    // Who takes a disk from the list owns it (an unplug can meet the module's exit).
    let next = || { let mut l = DISKS.lock(); l.iter().position(|d| d.handle == handle).map(|i| l.swap_remove(i)) };
    while let Some(d) = next() {
        d.gone.store(true, Ordering::Release);
        let t0 = kmod_kapi::sched::monotonic_ns();
        drop(d.disk.lock());
        let idx = d.blk_idx.load(Ordering::Acquire);
        let quiet = idx == usize::MAX || blkdev::remove(idx);
        kusb::bulk_close(d.pipe);
        kmod_rt::kinfo!("[USB-MSC] disk (slot handle {}) unplugged: block entry removed, drained in {} ms", handle,
                        kmod_kapi::sched::monotonic_ns().saturating_sub(t0) / 1_000_000);
        // Unregistered and without a request inside: nobody else has it.
        if quiet { drop(unsafe { Box::from_raw(d as *const UsbDisk as *mut UsbDisk) }); }
    }
}

const IDS: [kmod_abi::KmodDevId; 1] = [kmod_rt::usb(0xffff, 0xffff, 0x08_06_50, 0xFF_FF_FF)];

kmod_rt::module! {
    name: "usb_storage",
    init: init,
    exit: exit,
    ids: [kmod_rt::usb(0xffff, 0xffff, 0x08_06_50, 0xFF_FF_FF)],
}

fn init() -> i32 {
    if let Err(e) = kusb::class_register(&IDS, probe, Some(detach), 0) {
        kmod_rt::kerr!("usb_class_register failed: {}", e);
        return e;
    }
    0
}

fn exit() {
    let all: Vec<u64> = DISKS.lock().iter().map(|d| d.handle).collect();
    for h in all { detach(h, 0); }
}
