use crate::bus::*;
use crate::dev::{self, OpenState, UserMem};
use crate::stub::Stub;
use std::cell::RefCell;
use std::collections::BTreeMap;

/// Fake user memory: a sparse byte map.
struct Mem(RefCell<BTreeMap<usize, u8>>);
impl Mem {
    fn new() -> Self { Mem(RefCell::new(BTreeMap::new())) }
    fn put(&self, a: usize, b: &[u8]) { for (i, x) in b.iter().enumerate() { self.0.borrow_mut().insert(a + i, *x); } }
    fn get(&self, a: usize, n: usize) -> Vec<u8> { (0..n).map(|i| *self.0.borrow().get(&(a + i)).unwrap_or(&0)).collect() }
}
impl UserMem for Mem {
    fn read(&self, a: usize, b: &mut [u8]) -> bool { for (i, x) in b.iter_mut().enumerate() { *x = *self.0.borrow().get(&(a + i)).unwrap_or(&0); } true }
    fn write(&self, a: usize, b: &[u8]) -> bool { self.put(a, b); true }
}

fn smbus_arg(m: &Mem, at: usize, rw: u8, cmd: u8, sz: u32, data: &[u8]) {
    let mut h = [0u8; 16];
    h[0] = rw; h[1] = cmd; h[4..8].copy_from_slice(&sz.to_le_bytes());
    h[8..16].copy_from_slice(&((at + 64) as u64).to_le_bytes());
    m.put(at, &h);
    m.put(at + 64, data);
}

/// `DEV_WRITE` (the write policy) and the adapter table are shared: one test at a time.
fn serial() -> std::sync::MutexGuard<'static, ()> {
    static M: std::sync::Mutex<()> = std::sync::Mutex::new(());
    M.lock().unwrap_or_else(|e| e.into_inner())
}

fn stub() -> std::sync::Arc<Adapter> {
    let nr = register("stub", true, 0, Box::new(Stub::new())).unwrap();
    get(nr).unwrap()
}

#[test]
fn policy_matrix() {
    let _s = serial();
    // SPD and 0x08-0x0B: refused for every origin, knob or not.
    for dw in [false, true] {
        assert_eq!(smbus_policy(true, Origin::User, dw, 0x50, SMBUS_WRITE, size::BYTE_DATA), EPERM);
        assert_eq!(smbus_policy(true, Origin::User, dw, 0x57, SMBUS_WRITE, size::QUICK), EPERM);
        assert_eq!(smbus_policy(true, Origin::User, dw, 0x09, SMBUS_WRITE, size::WORD_DATA), EPERM);
        assert_eq!(smbus_policy(true, Origin::Kernel, dw, 0x50, SMBUS_WRITE, size::BYTE_DATA), EPERM);
    }
    // reads always pass
    assert_eq!(smbus_policy(true, Origin::User, false, 0x50, SMBUS_READ, size::BYTE_DATA), 0);
    // user writes elsewhere: EPERM unless dev_write
    assert_eq!(smbus_policy(true, Origin::User, false, 0x20, SMBUS_WRITE, size::BYTE_DATA), EPERM);
    assert_eq!(smbus_policy(true, Origin::User, true, 0x20, SMBUS_WRITE, size::BYTE_DATA), 0);
    // PROC_CALL is a write whatever the direction bit says
    assert_eq!(smbus_policy(false, Origin::User, false, 0x20, SMBUS_READ, size::PROC_CALL), EPERM);
    // QUICK write probe: allowed, except in the SPD/page-select and 0x50-0x5F windows
    assert_eq!(smbus_policy(false, Origin::User, false, 0x20, SMBUS_WRITE, size::QUICK), 0);
    assert_eq!(smbus_policy(false, Origin::User, false, 0x33, SMBUS_WRITE, size::QUICK), EPERM);
    assert_eq!(smbus_policy(false, Origin::User, false, 0x5A, SMBUS_WRITE, size::QUICK), EPERM);
    // kernel client on a protected bus: only the ee1004 page select
    assert_eq!(smbus_policy(true, Origin::Kernel, false, 0x36, SMBUS_WRITE, size::BYTE), 0);
    assert_eq!(smbus_policy(true, Origin::Kernel, false, 0x20, SMBUS_WRITE, size::BYTE), EPERM);
}

#[test]
fn ioctl_funcs_and_slave() {
    let _s = serial();
    let a = stub();
    let m = Mem::new();
    let mut st = OpenState::default();
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_FUNCS, 0x1000, &m), 0);
    let f = u64::from_le_bytes(m.get(0x1000, 8).try_into().unwrap());
    assert_ne!(f & func::SMBUS_QUICK as u64, 0);
    assert_eq!(f & func::I2C as u64, 0);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_SLAVE, 0x80, &m), EINVAL as i64);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_SLAVE, 0x50, &m), 0);
    assert_eq!(st.addr, 0x50);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_TENBIT, 1, &m), EINVAL as i64);
    assert_eq!(dev::ioctl(&a, &mut st, 0xdead, 0, &m), ENOTTY as i64);
    // a kernel client owns 0x51: I2C_SLAVE is EBUSY, FORCE is allowed
    assert_eq!(a.client_register(0x51, 7, "ee1004", None), 0);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_SLAVE, 0x51, &m), EBUSY as i64);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_SLAVE_FORCE, 0x51, &m), 0);
    assert_eq!(a.client_register(0x51, 8, "other", None), EBUSY);
}

#[test]
fn smbus_reads_and_refused_writes() {
    let _s = serial();
    let a = stub();
    let m = Mem::new();
    let mut st = OpenState::default();
    dev::ioctl(&a, &mut st, dev::I2C_SLAVE, 0x50, &m);
    // byte-data read of register 5 at 0x50 (stub content: i ^ (0x10 * device))
    smbus_arg(&m, 0x2000, SMBUS_READ, 5, size::BYTE_DATA, &[0; 34]);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_SMBUS, 0x2000, &m), 0);
    assert_eq!(m.get(0x2040, 1)[0], 5);
    // word read
    smbus_arg(&m, 0x2000, SMBUS_READ, 6, size::WORD_DATA, &[0; 34]);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_SMBUS, 0x2000, &m), 0);
    assert_eq!(m.get(0x2040, 2), vec![6, 7]);
    // I2C block read
    let mut d = [0u8; 34]; d[0] = 4;
    smbus_arg(&m, 0x2000, SMBUS_READ, 8, size::I2C_BLOCK_DATA, &d);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_SMBUS, 0x2000, &m), 0);
    assert_eq!(m.get(0x2040, 5), vec![4, 8, 9, 10, 11]);
    // a write to the SPD EEPROM is EPERM with the knob off AND on, and the byte is unchanged
    for dw in [false, true] {
        DEV_WRITE.store(dw, std::sync::atomic::Ordering::Relaxed);
        let mut w = [0u8; 34]; w[0] = 0xAA;
        smbus_arg(&m, 0x2000, SMBUS_WRITE, 5, size::BYTE_DATA, &w);
        assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_SMBUS, 0x2000, &m), EPERM as i64);
    }
    DEV_WRITE.store(false, std::sync::atomic::Ordering::Relaxed);
    smbus_arg(&m, 0x2000, SMBUS_READ, 5, size::BYTE_DATA, &[0; 34]);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_SMBUS, 0x2000, &m), 0);
    assert_eq!(m.get(0x2040, 1)[0], 5);
    // scratch device 0x20: EPERM by default, works with dev_write=1
    dev::ioctl(&a, &mut st, dev::I2C_SLAVE, 0x20, &m);
    let mut w = [0u8; 34]; w[0] = 0x77;
    smbus_arg(&m, 0x2000, SMBUS_WRITE, 3, size::BYTE_DATA, &w);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_SMBUS, 0x2000, &m), EPERM as i64);
    DEV_WRITE.store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_SMBUS, 0x2000, &m), 0);
    DEV_WRITE.store(false, std::sync::atomic::Ordering::Relaxed);
    // no device at 0x41: ENXIO
    dev::ioctl(&a, &mut st, dev::I2C_SLAVE, 0x41, &m);
    smbus_arg(&m, 0x2000, SMBUS_READ, 0, size::BYTE_DATA, &[0; 34]);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_SMBUS, 0x2000, &m), ENXIO as i64);
    // bad size / direction
    smbus_arg(&m, 0x2000, 2, 0, size::BYTE_DATA, &[0; 34]);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_SMBUS, 0x2000, &m), EINVAL as i64);
    smbus_arg(&m, 0x2000, SMBUS_READ, 0, 9, &[0; 34]);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_SMBUS, 0x2000, &m), EINVAL as i64);
}

#[test]
fn rdwr_and_raw_need_i2c_func() {
    let _s = serial();
    let a = stub();
    let m = Mem::new();
    let mut st = OpenState::default();
    let mut h = [0u8; 16];
    h[0..8].copy_from_slice(&0x3000u64.to_le_bytes());
    h[8..12].copy_from_slice(&1u32.to_le_bytes());
    m.put(0x2800, &h);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_RDWR, 0x2800, &m), EOPNOTSUPP as i64);
    assert_eq!(dev::read(&a, &st, 0x4000, 4, &m), EOPNOTSUPP as i64);
    h[8..12].copy_from_slice(&0u32.to_le_bytes());
    m.put(0x2800, &h);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_RDWR, 0x2800, &m), EINVAL as i64);
}

#[test]
fn unregister_gives_enodev() {
    let _s = serial();
    let a = stub();
    let m = Mem::new();
    let mut st = OpenState::default();
    assert_eq!(unregister(a.nr), 0);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_FUNCS, 0x1000, &m), ENODEV as i64);
    assert!(get(a.nr).is_none());
}

/// SMBus over raw I2C (the DesignWare path): the message sequences Linux emulation builds.
struct Raw { log: std::sync::Mutex<Vec<(u16, u16, Vec<u8>)>> }
impl Ops for Raw {
    fn functionality(&self) -> u32 { func::I2C | func::SMBUS_EMUL }
    fn master_xfer(&self, msgs: &mut [Msg]) -> i32 {
        for m in msgs.iter_mut() {
            if m.flags & M_RD != 0 { for (i, b) in m.buf.iter_mut().enumerate() { *b = 0xC0 + i as u8; } }
            self.log.lock().unwrap().push((m.addr, m.flags, m.buf.clone()));
        }
        msgs.len() as i32
    }
}

#[test]
fn emulation_message_shapes() {
    let _s = serial();
    let r = Raw { log: Default::default() };
    let mut d: SmbusData = [0; 34];
    assert_eq!(crate::smbus::emulate(&r, 0x2c, 0, SMBUS_READ, 0x10, size::WORD_DATA, &mut d), 0);
    assert_eq!(&d[..2], &[0xC0, 0xC1]);
    assert_eq!(*r.log.lock().unwrap(), vec![(0x2c, 0, vec![0x10]), (0x2c, M_RD, vec![0xC0, 0xC1])]);
    r.log.lock().unwrap().clear();
    d[0] = 0x12; d[1] = 0x34;
    assert_eq!(crate::smbus::emulate(&r, 0x2c, 0, SMBUS_WRITE, 0x11, size::WORD_DATA, &mut d), 0);
    assert_eq!(*r.log.lock().unwrap(), vec![(0x2c, 0, vec![0x11, 0x12, 0x34])]);
    r.log.lock().unwrap().clear();
    d[0] = 3;
    assert_eq!(crate::smbus::emulate(&r, 0x2c, 0, SMBUS_READ, 0x20, size::I2C_BLOCK_DATA, &mut d), 0);
    assert_eq!(&d[..4], &[3, 0xC0, 0xC1, 0xC2]);
    assert_eq!(crate::smbus::emulate(&r, 0x2c, 0, SMBUS_READ, 0, size::BLOCK_DATA, &mut d), EOPNOTSUPP);
    d[0] = 33;
    assert_eq!(crate::smbus::emulate(&r, 0x2c, 0, SMBUS_READ, 0, size::I2C_BLOCK_DATA, &mut d), EINVAL);
}

#[test]
fn raw_write_policy() {
    let _s = serial();
    let a = Msg { addr: 0x50, flags: 0, buf: vec![1, 2] };
    assert_eq!(msgs_policy(true, Origin::User, true, &[a]), EPERM);
    let r = Msg { addr: 0x50, flags: M_RD, buf: vec![0; 2] };
    assert_eq!(msgs_policy(true, Origin::User, false, &[r]), 0);
    let w = Msg { addr: 0x2c, flags: 0, buf: vec![1] };
    assert_eq!(msgs_policy(false, Origin::User, false, &[w]), EPERM);
}

struct RawOps;
impl Ops for RawOps {
    fn functionality(&self) -> u32 { func::I2C | func::SMBUS_QUICK }
    fn master_xfer(&self, msgs: &mut [Msg]) -> i32 { msgs.len() as i32 }
}

fn rdwr_msg(m: &Mem, addr: u16, flags: u16, len: u16) {
    let mut h = [0u8; 16];
    h[0..8].copy_from_slice(&0x3000u64.to_le_bytes());
    h[8..12].copy_from_slice(&1u32.to_le_bytes());
    m.put(0x2800, &h);
    let mut r = [0u8; 16];
    r[0..2].copy_from_slice(&addr.to_le_bytes());
    r[2..4].copy_from_slice(&flags.to_le_bytes());
    r[4..6].copy_from_slice(&len.to_le_bytes());
    r[8..16].copy_from_slice(&0x4000u64.to_le_bytes());
    m.put(0x3000, &r);
}

#[test]
fn rdwr_flag_whitelist() {
    let _s = serial();
    let nr = register("raw", false, 0, Box::new(RawOps)).unwrap();
    let a = get(nr).unwrap();
    let m = Mem::new();
    let mut st = OpenState::default();
    // REV_DIR_ADDR, TEN, RECV_LEN, NOSTART and any unknown bit: EINVAL, even with dev_write
    DEV_WRITE.store(true, std::sync::atomic::Ordering::Relaxed);
    for f in [0x2000u16, 0x10, 0x400, 0x4000, 0x1 | 0x2000, 0x0002, 0x0100] {
        rdwr_msg(&m, 0x20, f, 2);
        assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_RDWR, 0x2800, &m), EINVAL as i64, "flags {:#x}", f);
    }
    // allowed flags pass
    for f in [M_RD, M_RD | M_STOP, M_RD | M_DMA_SAFE, M_STOP] {
        rdwr_msg(&m, 0x20, f, 2);
        assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_RDWR, 0x2800, &m), 0, "flags {:#x}", f);
    }
    // the core refuses them too (in-kernel callers)
    let mut msgs = [Msg { addr: 0x20, flags: M_RD | 0x2000, buf: vec![0; 1] }];
    assert_eq!(a.master(Origin::Kernel, &mut msgs), EINVAL);
    // a write to a kernel-owned address is EBUSY, forced or not, dev_write or not
    assert_eq!(a.client_register(0x30, 7, "hid", None), 0);
    dev::ioctl(&a, &mut st, dev::I2C_SLAVE_FORCE, 0x30, &m);
    rdwr_msg(&m, 0x30, 0, 2);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_RDWR, 0x2800, &m), EBUSY as i64);
    rdwr_msg(&m, 0x30, M_RD, 2);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_RDWR, 0x2800, &m), 0);
    assert_eq!(dev::write(&a, &st, 0x4000, 2, &m), EBUSY as i64);
    assert_eq!(dev::read(&a, &st, 0x4000, 2, &m), 2);
    DEV_WRITE.store(false, std::sync::atomic::Ordering::Relaxed);
}

#[test]
fn smbus_owned_write_busy_and_copy_sizes() {
    let _s = serial();
    let a = stub();
    let m = Mem::new();
    let mut st = OpenState::default();
    assert_eq!(a.client_register(0x21, 7, "client", None), 0);
    dev::ioctl(&a, &mut st, dev::I2C_SLAVE_FORCE, 0x21, &m);
    DEV_WRITE.store(true, std::sync::atomic::Ordering::Relaxed);
    smbus_arg(&m, 0x2000, SMBUS_WRITE, 3, size::BYTE_DATA, &[0; 34]);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_SMBUS, 0x2000, &m), EBUSY as i64);
    smbus_arg(&m, 0x2000, SMBUS_WRITE, 0, size::QUICK, &[0; 34]);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_SMBUS, 0x2000, &m), EBUSY as i64);
    // forced read is still a read (ENXIO: nothing there)
    smbus_arg(&m, 0x2000, SMBUS_READ, 0, size::BYTE_DATA, &[0; 34]);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_SMBUS, 0x2000, &m), ENXIO as i64);
    DEV_WRITE.store(false, std::sync::atomic::Ordering::Relaxed);
    // copy sizes: a byte read touches 1 byte of user memory, a word read 2, nothing is read in for them
    dev::ioctl(&a, &mut st, dev::I2C_SLAVE, 0x50, &m);
    m.put(0x2040, &[0xEE; 34]);
    smbus_arg(&m, 0x2000, SMBUS_READ, 5, size::BYTE_DATA, &[0xEE; 34]);
    m.put(0x2040, &[0xEE; 34]);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_SMBUS, 0x2000, &m), 0);
    assert_eq!(m.get(0x2040, 3), vec![5, 0xEE, 0xEE]);
    smbus_arg(&m, 0x2000, SMBUS_READ, 6, size::WORD_DATA, &[0; 34]);
    m.put(0x2040, &[0xEE; 34]);
    assert_eq!(dev::ioctl(&a, &mut st, dev::I2C_SMBUS, 0x2000, &m), 0);
    assert_eq!(m.get(0x2040, 4), vec![6, 7, 0xEE, 0xEE]);
}
