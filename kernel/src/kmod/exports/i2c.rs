//! kapi exports: I2C/SMBus adapters and clients (lane i2ccore). The core (`drivers::i2c`) owns the registry,
//! the per-adapter mutex and the write policy; this file only wraps a module's ops table behind its gate, so an
//! adapter module can unload: the core drains and removes the adapter, open `/dev/i2c-N` fds answer ENODEV.
use super::*;
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use drivers::i2c::bus::{self, ClientOps, Msg, Ops, Origin, SmbusData};
use kmod_abi::{KI2cAdapterOps, KI2cClientOps, KI2cMsg};

struct ModAdapter { gate: Arc<crate::kmod::gate::Gate>, ops: KI2cAdapterOps, ctx: usize }
unsafe impl Send for ModAdapter {}
unsafe impl Sync for ModAdapter {}

impl Ops for ModAdapter {
    fn functionality(&self) -> u32 {
        self.gate.call(crate::kmod::gate::Class::Upper, || (self.ops.functionality)(self.ctx)).unwrap_or(0)
    }
    fn smbus_xfer(&self, addr: u16, flags: u16, rw: u8, cmd: u8, size: u32, data: &mut SmbusData) -> i32 {
        let Some(f) = self.ops.smbus_xfer else { return bus::EOPNOTSUPP };
        let p = data.as_mut_ptr();
        self.gate.call(crate::kmod::gate::Class::Upper, || f(self.ctx, addr, flags, rw, cmd, size, p)).unwrap_or(bus::ENODEV)
    }
    fn master_xfer(&self, msgs: &mut [Msg]) -> i32 {
        let Some(f) = self.ops.master_xfer else { return bus::EOPNOTSUPP };
        let mut k: Vec<KI2cMsg> = msgs.iter_mut()
            .map(|m| KI2cMsg { addr: m.addr, flags: m.flags, len: m.buf.len() as u16, _pad: 0, buf: m.buf.as_mut_ptr() })
            .collect();
        let (p, n) = (k.as_mut_ptr(), k.len());
        self.gate.call(crate::kmod::gate::Class::Upper, || f(self.ctx, p, n)).unwrap_or(bus::ENODEV)
    }
    fn quiesce(&self) {
        if let Some(f) = self.ops.quiesce { let _ = self.gate.call(crate::kmod::gate::Class::Upper, || f(self.ctx)); }
    }
}

struct ModClient { gate: Arc<crate::kmod::gate::Gate>, ops: KI2cClientOps, ctx: usize }
unsafe impl Send for ModClient {}
unsafe impl Sync for ModClient {}

impl ClientOps for ModClient {
    fn eeprom_read(&self, off: u32, buf: &mut [u8]) -> i32 {
        let Some(f) = self.ops.eeprom_read else { return bus::EOPNOTSUPP };
        let (p, n) = (buf.as_mut_ptr(), buf.len());
        self.gate.call(crate::kmod::gate::Class::Upper, || f(self.ctx, off, p, n)).unwrap_or(bus::ENODEV)
    }
}

fn client_handle(nr: u32, addr: u16) -> u64 { 1u64 << 32 | (nr as u64) << 16 | addr as u64 }

/// Register an adapter; the number `N` of `/dev/i2c-N` or -errno. `protect != 0` marks an SMBus host (SPD/EC/battery
/// bus): the always-refused write ranges apply. `ops` must be at least `size_of::<KI2cAdapterOps>()` bytes.
#[no_mangle]
pub extern "C" fn kapi_i2c_adapter_register(owner: KmodId, ops: *const KI2cAdapterOps, ctx: usize, name: *const u8, name_len: usize, protect: u32) -> i32 {
    if ops.is_null() || name.is_null() || name_len == 0 || name_len > 63 { return -22; }
    let o = unsafe { *ops };
    if (o.size as usize) < core::mem::size_of::<KI2cAdapterOps>() { return -22; }
    let Ok(nm) = core::str::from_utf8(unsafe { bytes(name, name_len) }) else { return -22 };
    let owner = crate::kmod::gate::owner(owner);
    let Some(gate) = crate::kmod::gate::get(owner) else { return -19 };
    match drivers::i2c::bus::register(nm, protect != 0, owner.0 as u32, Box::new(ModAdapter { gate, ops: o, ctx })) {
        Ok(nr) => { crate::kmod::registry::note_registration(owner, RegKind::I2C, nr as u64); nr as i32 }
        Err(e) => e,
    }
}

#[no_mangle]
pub extern "C" fn kapi_i2c_adapter_unregister(owner: KmodId, nr: u32) -> i32 {
    let owner = crate::kmod::gate::owner(owner);
    match bus::get(nr) { Some(a) if a.owner == owner.0 as u32 => {} _ => return -19 }
    let r = bus::unregister(nr);
    if r == 0 { crate::kmod::registry::drop_registration(owner, RegKind::I2C, nr as u64); }
    r
}

/// SMBus transfer from a kernel client: same policy gate as `/dev/i2c-N` (kernel origin: only the ee1004 page select
/// 0x36/0x37 may write on a protected bus). `data` is the 34-byte union in kernel memory.
#[no_mangle]
pub extern "C" fn kapi_i2c_smbus(_owner: KmodId, nr: u32, addr: u16, rw: u8, cmd: u8, size: u32, data: *mut u8) -> i32 {
    if data.is_null() { return -22; }
    let Some(a) = bus::get(nr) else { return -19 };
    let d = unsafe { &mut *(data as *mut SmbusData) };
    a.smbus(Origin::Kernel, addr, 0, rw, cmd, size, d)
}

/// Bind a kernel client to `addr` of adapter `nr` (EBUSY when taken); `/dev/i2c-N` `I2C_SLAVE` on it then answers EBUSY.
#[no_mangle]
pub extern "C" fn kapi_i2c_client_register(owner: KmodId, nr: u32, addr: u16, name: *const u8, name_len: usize, ops: *const KI2cClientOps, ctx: usize) -> i32 {
    if name.is_null() || name_len == 0 || name_len > 31 || addr > 0x7f { return -22; }
    let Ok(nm) = core::str::from_utf8(unsafe { bytes(name, name_len) }) else { return -22 };
    let owner = crate::kmod::gate::owner(owner);
    let Some(gate) = crate::kmod::gate::get(owner) else { return -19 };
    let Some(a) = bus::get(nr) else { return -19 };
    let cops: Option<Box<dyn ClientOps>> = if ops.is_null() { None } else {
        let o = unsafe { *ops };
        if (o.size as usize) < core::mem::size_of::<KI2cClientOps>() { return -22; }
        Some(Box::new(ModClient { gate, ops: o, ctx }))
    };
    let r = a.client_register(addr, owner.0 as u32, nm, cops);
    if r == 0 { crate::kmod::registry::note_registration(owner, RegKind::I2C, client_handle(nr, addr)); }
    r
}

#[no_mangle]
pub extern "C" fn kapi_i2c_client_unregister(owner: KmodId, nr: u32, addr: u16) -> i32 {
    let owner = crate::kmod::gate::owner(owner);
    let Some(a) = bus::get(nr) else { return -19 };
    let r = a.client_unregister(addr, owner.0 as u32);
    if r == 0 { crate::kmod::registry::drop_registration(owner, RegKind::I2C, client_handle(nr, addr)); }
    r
}

/// The adapter's host-controller I/O window, so AML accesses to it are serialised with the driver.
#[no_mangle]
pub extern "C" fn kapi_i2c_claim_io(owner: KmodId, nr: u32, base: u16, len: u16) -> i32 {
    let owner = crate::kmod::gate::owner(owner);
    match bus::get(nr) { Some(a) if a.owner == owner.0 as u32 => { a.claim_io(base, len); 0 } _ => -19 }
}

/// Registry release (failed init / unload): take back every adapter and client of `owner`.
pub fn i2c_release_owner(owner: KmodId) { bus::unregister_owner(owner.0 as u32); }
