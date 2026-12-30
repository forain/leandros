//! The SD card (`sdhci.rs`) as devices of the disk registry: vdb the root volume, vdc the boot FAT, mmcblk0 the whole card.
//! One source for the built-in driver and the module (`modules/sdhci`); what differs between them comes from `crate::kenv`.

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::blockdev::{BlkErr, BlockDevice, DiscardLimits};
use crate::sdhci;

/// The registry's sector here: the driver's own block.
const BLOCK: usize = 4096;
/// 512-byte sectors in one.
const SECTORS: u64 = (BLOCK / 512) as u64;
/// Size used when the driver could not read the card's: 256 GiB, so that the registry's bounds checks pass; the driver
/// refuses what is past the real end.
const UNKNOWN_BLOCKS: u64 = 1 << 26;

struct Card { idx: usize, blocks: u64 }

fn done(ok: bool) -> Result<(), BlkErr> { if ok { Ok(()) } else { Err(BlkErr::Io) } }

impl BlockDevice for Card {
    fn sector_size(&self) -> u32 { BLOCK as u32 }
    fn capacity_sectors(&self) -> u64 { self.blocks }
    fn read_sectors(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlkErr> {
        if buf.len() % BLOCK != 0 { return Err(BlkErr::BadBuffer); }
        crate::kenv::sd_activity();
        done(sdhci::read_blocks(self.idx, lba, buf))
    }
    fn write_sectors(&self, lba: u64, buf: &[u8]) -> Result<(), BlkErr> {
        if buf.len() % BLOCK != 0 { return Err(BlkErr::BadBuffer); }
        crate::kenv::sd_activity();
        done(sdhci::write_blocks(self.idx, lba, buf))
    }
    /// Panic / kexec flush: never waits for the controller lock.
    fn try_write_sectors(&self, lba: u64, buf: &[u8]) -> Result<(), BlkErr> {
        if buf.len() % BLOCK != 0 { return Err(BlkErr::BadBuffer); }
        done(sdhci::write_blocks_try(self.idx, lba, buf))
    }
    fn flush(&self) -> Result<(), BlkErr> { done(sdhci::flush(self.idx)) }
    fn discard(&self, lba: u64, nsect: u32) -> Result<(), BlkErr> {
        let (bytes, _) = sdhci::discard_limits(self.idx).ok_or(BlkErr::Unsupported)?;
        // The registry may not know the card's size (`UNKNOWN_BLOCKS`): the driver's own limit counts.
        if lba.checked_add(nsect as u64).map_or(true, |end| end > bytes / BLOCK as u64) { return Err(BlkErr::OutOfRange); }
        if self.read_only() { return Err(BlkErr::ReadOnly); }
        let n = nsect.checked_mul(SECTORS as u32).ok_or(BlkErr::OutOfRange)?;
        let _finish = crate::kenv::must_finish(); // per command, so that a killed task ends between two
        sdhci::discard(self.idx, lba * SECTORS, n)
    }
    /// Only the root file system's partition, and only with `sdhci.discard=1` on a card that has it. Not in the module.
    fn discard_limits(&self) -> Option<DiscardLimits> {
        if crate::kenv::IN_KMOD { return None; }
        let (_, max) = sdhci::discard_limits(self.idx)?;
        Some(DiscardLimits { granularity: 1, alignment: 0, max: max / SECTORS as u32 })
    }
    fn read_only(&self) -> bool { sdhci::read_only(self.idx) }
    /// The boot FAT and the whole card. Without the write grant the driver sends no write command at all.
    fn window_writes(&self) -> bool { sdhci::is_whole_card(self.idx) || sdhci::is_boot_fat(self.idx) }
    fn removable(&self) -> bool { false }
    fn name_class(&self) -> &'static str { if sdhci::is_whole_card(self.idx) { "mmcblk" } else { "vd" } }
    fn disk_name(&self) -> Option<&'static str> {
        Some(if sdhci::is_whole_card(self.idx) { "mmcblk0" } else { ["vda", "vdb", "vdc", "vdd"].get(self.idx).copied()? })
    }
    fn special(&self) -> bool { sdhci::is_boot_fat(self.idx) }
    fn logical_sector_size(&self) -> u32 { 512 }
    fn sys_parent(&self) -> &str { sdhci::sys_parent() }
}

/// The devices of the card after `sdhci::init`, in the order vdb, vdc, mmcblk0; none without a card.
pub fn probe_all() -> Vec<&'static dyn BlockDevice> {
    (0..sdhci::device_count()).filter_map(|idx| {
        let blocks = match sdhci::info(idx)?.total_blocks { 0 => UNKNOWN_BLOCKS, n => n };
        Some(&*Box::leak(Box::new(Card { idx, blocks })) as &'static dyn BlockDevice)
    }).collect()
}
