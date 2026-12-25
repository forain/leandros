//! Pure decisions behind the shutdown-time write-cache flush (host-tested in
//! `drivers/flush-tests`).

/// What an NVMe namespace flush must do.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum NvmeFlushPlan {
    /// Nothing was written or the controller has no volatile cache.
    Skip,
    /// Controller already took CC.SHN (shutdown notification): its cache is
    /// committed by definition and the queues are gone, so a Flush command
    /// cannot be sent and must not be reported as a failure.
    AlreadyCommitted,
    /// Send the Flush command.
    Send,
}

pub fn nvme_flush_plan(read_only: bool, vwc: bool, shut_down: bool) -> NvmeFlushPlan {
    if read_only || !vwc { NvmeFlushPlan::Skip }
    else if shut_down { NvmeFlushPlan::AlreadyCommitted }
    else { NvmeFlushPlan::Send }
}

/// Outcome of one disk's flush.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum FlushResult { Ok, Unsupported, Failed }

/// Per-class counts for the shutdown report.
#[derive(Debug, Default, PartialEq, Eq, Clone, Copy)]
pub struct FlushTally { pub ok: usize, pub unsupported: usize, pub failed: usize }

impl FlushTally {
    pub fn add(&mut self, r: FlushResult) {
        match r {
            FlushResult::Ok => self.ok += 1,
            FlushResult::Unsupported => self.unsupported += 1,
            FlushResult::Failed => self.failed += 1,
        }
    }
}

/// One slot of a sparse device table (the rpi5 SD table keeps slot 0 empty so
/// `/dev/vdb` stays index 1): an empty slot has nothing to flush and is not
/// counted at all; a present device is Ok or Failed.
pub fn slot_flush_result(present: bool, flush_ok: bool) -> Option<FlushResult> {
    if !present { None } else if flush_ok { Some(FlushResult::Ok) } else { Some(FlushResult::Failed) }
}

/// SD/MMC R1 card status: CURRENT_STATE (bits 12:9) and READY_FOR_DATA (bit 8).
pub const SD_ST_STATE_SHIFT: u32 = 9;
pub const SD_ST_STATE_TRAN: u32 = 4;
pub const SD_ST_READY_FOR_DATA: u32 = 1 << 8;
/// R1 error bits that make a flush fail (OUT_OF_RANGE, ..., ERROR; spec table 4-42).
pub const SD_ST_ERR_MASK: u32 = 0xFFF9_8008;

/// R1 bits that fail the request they come with (Linux `CMD_ERRORS`, drivers/mmc/core/block.c): out of range, address, block length, write
/// protected, ECC, card controller, general error. Not the bits about the command before (CRC, illegal command).
pub const SD_IO_ERR_MASK: u32 = 0xE438_0000;

/// A request reads out as failed in the answer to its own command.
pub fn sd_io_error(r1: u32) -> bool { r1 & SD_IO_ERR_MASK != 0 }

/// The card's answer to the CMD12 that the controller sent by itself after an open-ended request. The end of the card may be named in it, as
/// the card reads ahead (Linux ignores that bit there, too). Only an answer from the state such a CMD12 finds the card in is one:
/// 5 = data for a read, 6 = rcv for a write; anything else in the register is left alone.
pub fn sd_stop_error(is_write: bool, r1: u32) -> bool {
    r1 >> SD_ST_STATE_SHIFT & 0xF == if is_write { 6 } else { 5 } && r1 & SD_IO_ERR_MASK & !(1 << 31) != 0
}

/// What a CMD13 answer after a write says. Only what is wrong with the write counts. A card that still waits for data (rcv) or sends some
/// (data) will not get out of it by waiting: the write did not end.
pub fn sd_write_state(r1: u32) -> SdProg {
    if sd_io_error(r1) { return SdProg::Error; }
    match r1 >> SD_ST_STATE_SHIFT & 0xF {
        SD_ST_STATE_TRAN if r1 & SD_ST_READY_FOR_DATA != 0 => SdProg::Done,
        5 | 6 => SdProg::Error,
        _ => SdProg::Busy,
    }
}

/// What one CMD13 answer says about a flush wait.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum SdProg { Done, Busy, Error }

/// The card is done programming when it is back in `tran` and READY_FOR_DATA
/// is set; `prg` (7) or a cleared READY bit means the last write is still
/// being programmed. Error bits fail the flush.
pub fn sd_prog_state(r1: u32) -> SdProg {
    if r1 & SD_ST_ERR_MASK != 0 { return SdProg::Error; }
    let st = (r1 >> SD_ST_STATE_SHIFT) & 0xF;
    if st == SD_ST_STATE_TRAN && r1 & SD_ST_READY_FOR_DATA != 0 { SdProg::Done } else { SdProg::Busy }
}
