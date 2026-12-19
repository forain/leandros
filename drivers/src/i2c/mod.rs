//! In-kernel I2C / SMBus core (lane i2ccore): adapter registry, per-adapter mutex, the write policy gate
//! (orch design lapsmbus-pmc section 4), SMBus-over-I2C emulation, the `/dev/i2c-N` ioctl logic (Linux
//! i2c-dev ABI) and a test stub adapter. Pure logic over `alloc`; the char-device plumbing is in the kernel.
//! Files are path-included by `drivers/i2c-tests` for host tests, so they only name `super::`.

pub mod bus;
pub mod dev;
pub mod smbus;
pub mod stub;

pub(crate) fn log(s: &str) { crate::pci::serial_debug(s); }
