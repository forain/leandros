//! Firmware interface layer: what the cfg/netdev code needs from the BCDC/SDPCM protocol code.
use super::bus::BusError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FwError {
    Bus(BusError),
    Timeout,
    /// Firmware returned a negative BCME status.
    Status(i32),
    TooLong,
}

/// Receives what the firmware sends up.
pub trait RxSink {
    /// A whole Ethernet frame with ethertype 0x886c (bcmeth + brcmf_event_msg), BCDC header stripped.
    fn on_event(&mut self, frame: &[u8]);
    /// A data Ethernet frame (802.3), BCDC header stripped.
    fn on_data(&mut self, frame: &[u8]);
}

/// Received frames that ended on the bus side, by cause, since the firmware was started.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BusRx {
    /// SDPCM frames read, of every channel.
    pub frames: u32,
    /// Jumps in the firmware's frame sequence: it sent frames that were not read (one jump can be several).
    pub seq_gaps: u32,
    /// Superframes, which the driver does not take apart.
    pub glom: u32,
    /// Bad hardware tag or SDPCM header.
    pub bad_header: u32,
    /// Reads given up and terminated.
    pub aborted: u32,
    /// Frames refused by the SDPCM layer for any reason (`bad_header` is part of it).
    pub refused: u32,
    /// Bad BCDC header.
    pub bad_bcdc: u32,
    /// No room while a control request waited, or a header longer than the frame.
    pub no_room: u32,
    /// Frames of the event EtherType on the data channel.
    pub event_type: u32,
}

pub trait Fwil {
    /// The bus side's receive counters; None when there is no such bus.
    fn bus_rx(&self) -> Option<BusRx> { None }
    /// WLC_* ioctl get; returns the number of bytes the firmware wrote back into `buf`.
    fn cmd_get(&mut self, cmd: u32, buf: &mut [u8]) -> Result<usize, FwError>;
    fn cmd_set(&mut self, cmd: u32, buf: &[u8]) -> Result<(), FwError>;
    /// iovar get. `buf` holds parameters on input and the result on output.
    fn iovar_get(&mut self, name: &str, buf: &mut [u8]) -> Result<usize, FwError>;
    fn iovar_set(&mut self, name: &str, buf: &[u8]) -> Result<(), FwError>;
    /// Sends one Ethernet frame.
    fn tx_data(&mut self, frame: &[u8]) -> Result<(), FwError>;
    /// Services the bus once: drains received frames into `sink`. Never blocks longer than `budget_us`.
    fn poll(&mut self, sink: &mut dyn RxSink, budget_us: u32) -> Result<(), FwError>;
}
