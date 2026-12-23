//! SDHCI SD card (Raspberry Pi 5 / BCM2712, QEMU raspi4b) as a loadable module: the SAME driver source as
//! the built-in (`drivers/src/sdhci.rs`) with `kenv` pointing at the kmod-kapi shim. The card goes through
//! `kapi_blk_register` under the names of the built-in driver: vdb the root volume, vdc the boot FAT, mmcblk0 the whole card.
//! The board is a build feature (`rpi5` / `raspi4b`, passed by kmod-build.sh). Autoload by DT compatible
//! (the Pi 5 SD controller / the BCM2711 EMMC2) and listed in modules/BOOT for root-on-SD.
#![no_std]

extern crate alloc;
use core::sync::atomic::{AtomicBool, Ordering};

mod kenv {
    pub use kmod_kapi::blk::env::*;

    static QUIESCE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
    extern "C" fn quiesce_tramp(_ctx: usize) -> bool {
        let f = QUIESCE.load(core::sync::atomic::Ordering::Acquire);
        if f == 0 { return true; }
        let f: fn() -> bool = unsafe { core::mem::transmute(f) };
        f()
    }
    /// Register the kexec bus-master stop hook (device stage) through `kapi_dma_quiesce_register`.
    pub fn dma_quiesce_register(name: &'static str, f: fn() -> bool) {
        QUIESCE.store(f as usize, core::sync::atomic::Ordering::Release);
        let _ = kmod_kapi::plat::dma_quiesce_register(name, kmod_kapi::plat::quiesce_stage::DEVICE, quiesce_tramp, 0);
    }
}

// The driver source names the kernel's `crate::kdiag`.
mod kdiag {
    pub use kmod_kapi::kdiag::*;
}

// Pi 5 only: the UHS-I voltage switch drives two gio_aon lines (`kapi_pi5_pins`) and the card-MBR parser is pure logic.
#[cfg(feature = "rpi5")]
mod bcm2712_gpio {
    #[derive(Clone, Copy, PartialEq, Eq)]
    #[allow(dead_code)] // the kernel's variants
    pub enum Chip { Gio, GioAon }
    pub fn gpio_get(chip: Chip, line: u32) -> Result<bool, i32> {
        if chip != Chip::GioAon { return Err(-19); }
        match line { 3 => kmod_kapi::plat::pi5_sd_io_1v8_get(), 4 => kmod_kapi::plat::pi5_sd_power_get(), _ => Err(-22) }
    }
    pub fn gpio_set_output(chip: Chip, line: u32, on: bool) -> Result<(), i32> {
        if chip != Chip::GioAon { return Err(-19); }
        match line { 3 => kmod_kapi::plat::pi5_sd_io_1v8_set(on), 4 => kmod_kapi::plat::pi5_sd_power_set(on), _ => Err(-22) }
    }
}
#[path = "../../../drivers/src/blockdev.rs"]
#[allow(dead_code)] // shared source: the kernel build checks it
mod blockdev;
#[path = "../../../drivers/src/partscan.rs"]
#[allow(dead_code)] // shared source: the kernel build checks it
mod partscan;
#[path = "../../../drivers/src/flush_logic.rs"]
#[allow(dead_code)] // shared source: the kernel build checks it
mod flush_logic;
#[path = "../../../drivers/src/blkmod.rs"]
#[allow(dead_code, unused_imports)] // shared source: the kernel build checks it
mod blkdev;
#[path = "../../../drivers/src/rpi_misc_logic.rs"]
#[allow(dead_code)]
mod rpi_misc_logic;
#[path = "../../../drivers/src/sdhci.rs"]
#[allow(dead_code)] // shared source: the kernel build checks it
mod sdhci;

/// What `sdhci::info` returns on the kernel side (`drivers::BlkDevInfo`).
pub struct BlkDevInfo {
    pub total_blocks: u64,
    pub block_size: u32,
    pub fstype: Option<&'static str>,
}

kmod_rt::module! {
    name: "sdhci",
    init: init,
    of: ["brcm,bcm2712-sdhci", "brcm,bcm2711-emmc2"]
}

/// The SD card as a `BlockDevice`: 4096-byte logical blocks, the way the driver's own block API is shaped.
struct Card { idx: usize, blocks: u64 }

impl blockdev::BlockDevice for Card {
    fn sector_size(&self) -> u32 { 4096 }
    fn capacity_sectors(&self) -> u64 { self.blocks }
    fn read_sectors(&self, lba: u64, buf: &mut [u8]) -> Result<(), blockdev::BlkErr> {
        if buf.len() % 4096 != 0 { return Err(blockdev::BlkErr::Io); }
        if sdhci::read_blocks(self.idx, lba, buf) { Ok(()) } else { Err(blockdev::BlkErr::Io) }
    }
    fn write_sectors(&self, lba: u64, buf: &[u8]) -> Result<(), blockdev::BlkErr> {
        if buf.len() % 4096 != 0 { return Err(blockdev::BlkErr::Io); }
        if sdhci::write_blocks(self.idx, lba, buf) { Ok(()) } else { Err(blockdev::BlkErr::Io) }
    }
    /// Panic / kexec flush: never waits for the controller lock.
    fn try_write_sectors(&self, lba: u64, buf: &[u8]) -> Result<(), blockdev::BlkErr> {
        if buf.len() % 4096 != 0 { return Err(blockdev::BlkErr::Io); }
        if sdhci::write_blocks_try(self.idx, lba, buf) { Ok(()) } else { Err(blockdev::BlkErr::Io) }
    }
    fn flush(&self) -> Result<(), blockdev::BlkErr> { if sdhci::flush(self.idx) { Ok(()) } else { Err(blockdev::BlkErr::Io) } }
    fn read_only(&self) -> bool { sdhci::read_only(self.idx) }
    fn removable(&self) -> bool { false }
    fn name_class(&self) -> &'static str { if sdhci::is_whole_card(self.idx) { "mmcblk" } else { "vd" } }
    fn disk_name(&self) -> Option<&'static str> {
        Some(if sdhci::is_whole_card(self.idx) { "mmcblk0" } else { ["vda", "vdb", "vdc", "vdd"].get(self.idx).copied()? })
    }
    fn special(&self) -> bool { sdhci::is_boot_fat(self.idx) }
    fn logical_sector_size(&self) -> u32 { 512 }
}

/// The driver does not read C_SIZE yet (`sdhci::info` reports 0). Claim 256 GiB of 4 KiB blocks so the registry's
/// bounds checks pass; reads past the real end fail in the driver.
const UNKNOWN_BLOCKS: u64 = 1 << 26;

/// `/proc/leandros_sd`: the text into `buf`, its length returned.
extern "C" fn proc_text(_ctx: usize, buf: *mut u8, cap: usize) -> isize {
    let Some(t) = sdhci::proc_text() else { return 0 };
    let n = t.len().min(cap);
    unsafe { core::ptr::copy_nonoverlapping(t.as_ptr(), buf, n); }
    n as isize
}

static DONE: AtomicBool = AtomicBool::new(false);

fn init() -> i32 {
    if DONE.swap(true, Ordering::SeqCst) { return -16; }
    sdhci::configure(kmod_kapi::cmdline());
    sdhci::init();
    let mut found = 0;
    for idx in 0..sdhci::device_count() {
        let Some(info) = sdhci::info(idx) else { continue };
        let card = alloc::boxed::Box::leak(alloc::boxed::Box::new(Card { idx, blocks: if info.total_blocks != 0 { info.total_blocks } else { UNKNOWN_BLOCKS } }));
        if blkdev::register(card).is_ok() { found += 1; }
    }
    if found == 0 { return -19; }
    let _ = kmod_kapi::plat::proc_sd_register(proc_text, 0); // /proc/leandros_sd
    0
}
