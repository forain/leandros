extern crate alloc;

pub(crate) fn log(_s: &str) {}

#[path = "../../src/i2c/bus.rs"]
pub mod bus;
#[path = "../../src/i2c/smbus.rs"]
pub mod smbus;
#[path = "../../src/i2c/dev.rs"]
pub mod dev;
#[path = "../../src/i2c/stub.rs"]
pub mod stub;

#[cfg(test)]
mod tests;
