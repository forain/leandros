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
