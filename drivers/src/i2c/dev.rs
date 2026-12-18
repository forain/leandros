//! The `/dev/i2c-N` ABI (Linux `include/uapi/linux/i2c-dev.h`): ioctl decode, per-open state, read/write.
//! User memory is reached through [`UserMem`] only, so the adapter never sees a user pointer and the logic is host-testable.

use super::bus::*;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

pub const I2C_RETRIES: u32 = 0x0701;
pub const I2C_TIMEOUT: u32 = 0x0702;
pub const I2C_SLAVE: u32 = 0x0703;
pub const I2C_TENBIT: u32 = 0x0704;
pub const I2C_FUNCS: u32 = 0x0705;
pub const I2C_SLAVE_FORCE: u32 = 0x0706;
pub const I2C_RDWR: u32 = 0x0707;
pub const I2C_PEC: u32 = 0x0708;
pub const I2C_SMBUS: u32 = 0x0720;

pub const RDWR_MAX_MSGS: usize = 42;
pub const RDWR_MAX_BYTES: usize = 8192;

pub trait UserMem {
    fn read(&self, addr: usize, buf: &mut [u8]) -> bool;
    fn write(&self, addr: usize, buf: &[u8]) -> bool;
}

#[derive(Clone, Copy, Default)]
pub struct OpenState { pub addr: u16, pub force: bool, pub pec: bool, pub retries: u32, pub timeout: u32 }

fn rd_arr<const N: usize>(m: &dyn UserMem, a: usize) -> Option<[u8; N]> { let mut b = [0u8; N]; if m.read(a, &mut b) { Some(b) } else { None } }
fn u16le(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
fn u32le(b: &[u8], o: usize) -> u32 { u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }
fn u64le(b: &[u8], o: usize) -> u64 { let mut x = [0u8; 8]; x.copy_from_slice(&b[o..o + 8]); u64::from_le_bytes(x) }

pub fn ioctl(a: &Arc<Adapter>, st: &mut OpenState, cmd: u32, arg: usize, m: &dyn UserMem) -> i64 {
    if a.is_dead() { return ENODEV as i64; }
    match cmd {
        I2C_SLAVE | I2C_SLAVE_FORCE => {
            // 10-bit addresses are not offered (no `func::TEN_BIT`): anything above 0x7f is EINVAL.
            if arg > 0x7f { return EINVAL as i64; }
            if cmd == I2C_SLAVE && a.addr_owned(arg as u16) { return EBUSY as i64; }
            st.addr = arg as u16;
            st.force = cmd == I2C_SLAVE_FORCE;
            0
        }
        I2C_TENBIT => if arg != 0 { EINVAL as i64 } else { 0 },
        I2C_PEC => {
            if arg != 0 && a.functionality() & func::SMBUS_PEC == 0 { return EINVAL as i64; }
            st.pec = arg != 0;
            0
        }
        I2C_RETRIES => { st.retries = arg as u32; 0 }
        I2C_TIMEOUT => { st.timeout = (arg as u32).saturating_mul(10); 0 } // ms, as Linux (10 ms units in)
        I2C_FUNCS => if m.write(arg, &(a.functionality() as u64).to_le_bytes()) { 0 } else { EFAULT as i64 },
        I2C_RDWR => rdwr(a, arg, m),
        I2C_SMBUS => smbus_ioctl(a, st, arg, m),
        _ => ENOTTY as i64,
    }
}

fn rdwr(a: &Arc<Adapter>, arg: usize, m: &dyn UserMem) -> i64 {
    // struct i2c_rdwr_ioctl_data { struct i2c_msg *msgs; __u32 nmsgs; }  (16 bytes on LP64)
    let Some(h) = rd_arr::<16>(m, arg) else { return EFAULT as i64 };
    let (ptr, n) = (u64le(&h, 0) as usize, u32le(&h, 8) as usize);
    if n == 0 || n > RDWR_MAX_MSGS { return EINVAL as i64; }
    let mut raw = vec![0u8; n * 16];
    if !m.read(ptr, &mut raw) { return EFAULT as i64; }
    let mut msgs: Vec<Msg> = Vec::with_capacity(n);
    let mut bufs: Vec<usize> = Vec::with_capacity(n);
    let mut total = 0usize;
    for i in 0..n {
        let r = &raw[i * 16..i * 16 + 16];
        let (addr, flags, len, buf) = (u16le(r, 0), u16le(r, 2), u16le(r, 4) as usize, u64le(r, 8) as usize);
        if flags & !M_ALLOWED != 0 { return EINVAL as i64; }
        if addr > 0x7f { return EINVAL as i64; }
        // A write message to an address a kernel client owns is refused whatever I2C_SLAVE_FORCE / dev_write say.
        if flags & M_RD == 0 && a.addr_owned(addr) { return EBUSY as i64; }
        total += len;
        if total > RDWR_MAX_BYTES { return EINVAL as i64; }
        let mut b = vec![0u8; len];
        if flags & M_RD == 0 && len != 0 && !m.read(buf, &mut b) { return EFAULT as i64; }
        msgs.push(Msg { addr, flags, buf: b });
        bufs.push(buf);
    }
    if a.functionality() & func::I2C == 0 { return EOPNOTSUPP as i64; }
    let r = a.master(Origin::User, &mut msgs);
    if r < 0 { return r as i64; }
    for (i, mm) in msgs.iter().enumerate() {
        if mm.flags & M_RD != 0 && !mm.buf.is_empty() && !m.write(bufs[i], &mm.buf) { return EFAULT as i64; }
    }
    0
}

fn smbus_ioctl(a: &Arc<Adapter>, st: &OpenState, arg: usize, m: &dyn UserMem) -> i64 {
    // struct i2c_smbus_ioctl_data { __u8 read_write; __u8 command; __u32 size; union i2c_smbus_data *data; } (16 bytes)
    let Some(h) = rd_arr::<16>(m, arg) else { return EFAULT as i64 };
    let (rw, cmd, sz, dp) = (h[0], h[1], u32le(&h, 4), u64le(&h, 8) as usize);
    if rw != SMBUS_READ && rw != SMBUS_WRITE { return EINVAL as i64; }
    if !matches!(sz, size::QUICK | size::BYTE | size::BYTE_DATA | size::WORD_DATA | size::PROC_CALL | size::BLOCK_DATA
        | size::I2C_BLOCK_BROKEN | size::BLOCK_PROC_CALL | size::I2C_BLOCK_DATA) { return EINVAL as i64; }
    let is_write = rw == SMBUS_WRITE || sz == size::PROC_CALL || sz == size::BLOCK_PROC_CALL;
    // Force is for reads only: a write to a kernel-owned address is EBUSY.
    if is_write && a.addr_owned(st.addr) { return EBUSY as i64; }
    let needs_data = !(sz == size::QUICK || (sz == size::BYTE && rw == SMBUS_WRITE));
    // Bytes of `union i2c_smbus_data` that cross the user boundary (Linux i2cdev_ioctl_smbus): 1, 2 or 34.
    let dlen = match sz {
        size::BYTE | size::BYTE_DATA => 1,
        size::WORD_DATA | size::PROC_CALL => 2,
        _ => 34,
    };
    // Copy in only what the transfer consumes: write payloads, and the length/argument of block reads and calls.
    let copy_in = needs_data && (rw == SMBUS_WRITE
        || matches!(sz, size::PROC_CALL | size::BLOCK_PROC_CALL | size::I2C_BLOCK_DATA | size::I2C_BLOCK_BROKEN));
    let mut data: SmbusData = [0; 34];
    if needs_data && dp == 0 { return EINVAL as i64; }
    if copy_in && !m.read(dp, &mut data[..dlen]) { return EFAULT as i64; }
    if matches!(sz, size::BLOCK_DATA | size::I2C_BLOCK_BROKEN | size::BLOCK_PROC_CALL | size::I2C_BLOCK_DATA)
        && copy_in && data[0] > 32 { return EINVAL as i64; }
    let flags = if st.pec { CLIENT_PEC } else { 0 };
    let r = a.smbus(Origin::User, st.addr, flags, rw, cmd, sz, &mut data);
    if r < 0 { return r as i64; }
    if needs_data && (rw == SMBUS_READ || sz == size::PROC_CALL || sz == size::BLOCK_PROC_CALL)
        && !m.write(dp, &data[..dlen]) { return EFAULT as i64; }
    0
}

/// `read(2)` on the fd: one raw I2C read from the `I2C_SLAVE` address.
pub fn read(a: &Arc<Adapter>, st: &OpenState, buf: usize, count: usize, m: &dyn UserMem) -> i64 {
    if count > RDWR_MAX_BYTES { return EINVAL as i64; }
    if a.functionality() & func::I2C == 0 { return EOPNOTSUPP as i64; }
    let mut msgs = [Msg { addr: st.addr, flags: M_RD, buf: vec![0; count] }];
    let r = a.master(Origin::User, &mut msgs);
    if r < 0 { return r as i64; }
    if count != 0 && !m.write(buf, &msgs[0].buf) { return EFAULT as i64; }
    count as i64
}

/// `write(2)` on the fd: one raw I2C write to the `I2C_SLAVE` address (policy-gated).
pub fn write(a: &Arc<Adapter>, st: &OpenState, buf: usize, count: usize, m: &dyn UserMem) -> i64 {
    if count > RDWR_MAX_BYTES { return EINVAL as i64; }
    if a.functionality() & func::I2C == 0 { return EOPNOTSUPP as i64; }
    if a.addr_owned(st.addr) { return EBUSY as i64; }
    let mut b = vec![0u8; count];
    if count != 0 && !m.read(buf, &mut b) { return EFAULT as i64; }
    let mut msgs = [Msg { addr: st.addr, flags: 0, buf: b }];
    let r = a.master(Origin::User, &mut msgs);
    if r < 0 { return r as i64; }
    count as i64
}
