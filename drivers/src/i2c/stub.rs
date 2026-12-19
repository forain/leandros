//! A fake SMBus host for tests (`i2c.stub=1`): eight 256-byte EEPROMs at 0x50-0x57 and a scratch device at 0x20.
//! Register `protect` so the always-refused ranges apply exactly as on a real i801.

use super::bus::{func, size, Ops, SmbusData, EINVAL, ENXIO, SMBUS_READ};
use spin::Mutex;

pub struct Stub { mem: Mutex<[[u8; 256]; 9]> }

impl Stub {
    pub fn new() -> Self {
        let mut m = [[0u8; 256]; 9];
        for (d, row) in m.iter_mut().enumerate() { for (i, b) in row.iter_mut().enumerate() { *b = (i as u8) ^ (0x10 * d as u8); } }
        Stub { mem: Mutex::new(m) }
    }
    fn slot(addr: u16) -> Option<usize> { match addr { 0x50..=0x57 => Some((addr - 0x50) as usize), 0x20 => Some(8), _ => None } }
}

impl Ops for Stub {
    fn functionality(&self) -> u32 {
        func::SMBUS_QUICK | func::SMBUS_BYTE | func::SMBUS_BYTE_DATA | func::SMBUS_WORD_DATA | func::SMBUS_I2C_BLOCK
    }
    fn smbus_xfer(&self, addr: u16, _flags: u16, rw: u8, cmd: u8, sz: u32, data: &mut SmbusData) -> i32 {
        let Some(s) = Self::slot(addr) else { return ENXIO };
        let mut m = self.mem.lock();
        let c = cmd as usize;
        let rd = rw == SMBUS_READ;
        match sz {
            size::QUICK => 0,
            size::BYTE => { if rd { data[0] = m[s][c]; } 0 } // no pointer state: BYTE reads register 0 of the cmd-less call
            size::BYTE_DATA => { if rd { data[0] = m[s][c]; } else { m[s][c] = data[0]; } 0 }
            size::WORD_DATA => {
                if c > 254 { return EINVAL; }
                if rd { data[0] = m[s][c]; data[1] = m[s][c + 1]; } else { m[s][c] = data[0]; m[s][c + 1] = data[1]; }
                0
            }
            size::I2C_BLOCK_DATA => {
                let n = data[0] as usize;
                if n == 0 || n > 32 || c + n > 256 { return EINVAL; }
                if rd { for i in 0..n { data[1 + i] = m[s][c + i]; } } else { for i in 0..n { m[s][c + i] = data[1 + i]; } }
                0
            }
            _ => super::bus::EOPNOTSUPP,
        }
    }
}
