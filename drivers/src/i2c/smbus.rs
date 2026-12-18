//! SMBus over raw I2C (Linux `i2c_smbus_xfer_emulated`, without PEC and without SMBus block reads, which need
//! `I2C_M_RECV_LEN`). Used for adapters such as DesignWare that have no SMBus engine.

use super::bus::{size, Msg, Ops, SmbusData, EINVAL, EOPNOTSUPP, M_RD, SMBUS_READ};
use alloc::vec;
use alloc::vec::Vec;

fn wr(addr: u16, buf: Vec<u8>) -> Msg { Msg { addr, flags: 0, buf } }
fn rd(addr: u16, n: usize) -> Msg { Msg { addr, flags: M_RD, buf: vec![0; n] } }

pub fn emulate(ops: &dyn Ops, addr: u16, _flags: u16, rw: u8, cmd: u8, sz: u32, data: &mut SmbusData) -> i32 {
    let read = rw == SMBUS_READ;
    let mut msgs: Vec<Msg> = Vec::new();
    // (index of the message whose buffer holds the reply, how to unpack it)
    let mut reply: Option<usize> = None;
    match sz {
        size::QUICK => msgs.push(Msg { addr, flags: if read { M_RD } else { 0 }, buf: Vec::new() }),
        size::BYTE => if read { msgs.push(rd(addr, 1)); reply = Some(0); } else { msgs.push(wr(addr, vec![cmd])); },
        size::BYTE_DATA => if read {
            msgs.push(wr(addr, vec![cmd])); msgs.push(rd(addr, 1)); reply = Some(1);
        } else { msgs.push(wr(addr, vec![cmd, data[0]])); },
        size::WORD_DATA => if read {
            msgs.push(wr(addr, vec![cmd])); msgs.push(rd(addr, 2)); reply = Some(1);
        } else { msgs.push(wr(addr, vec![cmd, data[0], data[1]])); },
        size::PROC_CALL => {
            msgs.push(wr(addr, vec![cmd, data[0], data[1]])); msgs.push(rd(addr, 2)); reply = Some(1);
        }
        size::BLOCK_DATA => {
            if read { return EOPNOTSUPP; }
            let n = data[0] as usize;
            if n == 0 || n > 32 { return EINVAL; }
            let mut b = vec![cmd, n as u8];
            b.extend_from_slice(&data[1..=n]);
            msgs.push(wr(addr, b));
        }
        size::I2C_BLOCK_DATA | size::I2C_BLOCK_BROKEN => {
            let n = data[0] as usize;
            if n == 0 || n > 32 { return EINVAL; }
            if read { msgs.push(wr(addr, vec![cmd])); msgs.push(rd(addr, n)); reply = Some(1); }
            else { let mut b = vec![cmd]; b.extend_from_slice(&data[1..=n]); msgs.push(wr(addr, b)); }
        }
        _ => return EOPNOTSUPP,
    }
    let n = msgs.len() as i32;
    let r = ops.master_xfer(&mut msgs);
    if r < 0 { return r; }
    if r != n { return super::bus::ENXIO; }
    if let Some(i) = reply {
        let b = &msgs[i].buf;
        match sz {
            size::I2C_BLOCK_DATA | size::I2C_BLOCK_BROKEN => { data[0] = b.len() as u8; data[1..=b.len()].copy_from_slice(b); }
            _ => data[..b.len()].copy_from_slice(b),
        }
    }
    0
}
