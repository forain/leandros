//! Adapter registry and policy gate. `register` hands out the `N` of `/dev/i2c-N` (never reused).

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use spin::Mutex;

pub const EPERM: i32 = -1;
pub const ENOENT: i32 = -2;
pub const ENXIO: i32 = -6;
pub const EFAULT: i32 = -14;
pub const EBUSY: i32 = -16;
pub const EEXIST: i32 = -17;
pub const ENODEV: i32 = -19;
pub const EINVAL: i32 = -22;
pub const ENOTTY: i32 = -25;
pub const EOPNOTSUPP: i32 = -95;

pub mod func {
    pub const I2C: u32 = 0x1;
    pub const TEN_BIT: u32 = 0x2;
    pub const PROTOCOL_MANGLING: u32 = 0x4;
    pub const SMBUS_PEC: u32 = 0x8;
    pub const NOSTART: u32 = 0x10;
    pub const SMBUS_BLOCK_PROC_CALL: u32 = 0x8000;
    pub const SMBUS_QUICK: u32 = 0x1_0000;
    pub const SMBUS_READ_BYTE: u32 = 0x2_0000;
    pub const SMBUS_WRITE_BYTE: u32 = 0x4_0000;
    pub const SMBUS_READ_BYTE_DATA: u32 = 0x8_0000;
    pub const SMBUS_WRITE_BYTE_DATA: u32 = 0x10_0000;
    pub const SMBUS_READ_WORD_DATA: u32 = 0x20_0000;
    pub const SMBUS_WRITE_WORD_DATA: u32 = 0x40_0000;
    pub const SMBUS_PROC_CALL: u32 = 0x80_0000;
    pub const SMBUS_READ_BLOCK_DATA: u32 = 0x100_0000;
    pub const SMBUS_WRITE_BLOCK_DATA: u32 = 0x200_0000;
    pub const SMBUS_READ_I2C_BLOCK: u32 = 0x400_0000;
    pub const SMBUS_WRITE_I2C_BLOCK: u32 = 0x800_0000;
    pub const SMBUS_BYTE: u32 = SMBUS_READ_BYTE | SMBUS_WRITE_BYTE;
    pub const SMBUS_BYTE_DATA: u32 = SMBUS_READ_BYTE_DATA | SMBUS_WRITE_BYTE_DATA;
    pub const SMBUS_WORD_DATA: u32 = SMBUS_READ_WORD_DATA | SMBUS_WRITE_WORD_DATA;
    pub const SMBUS_I2C_BLOCK: u32 = SMBUS_READ_I2C_BLOCK | SMBUS_WRITE_I2C_BLOCK;
    /// What Linux's `I2C_FUNC_SMBUS_EMUL` says an adapter with raw I2C gets from SMBus emulation (no PEC, no read-block).
    pub const SMBUS_EMUL: u32 = SMBUS_QUICK | SMBUS_BYTE | SMBUS_BYTE_DATA | SMBUS_WORD_DATA | SMBUS_PROC_CALL
        | SMBUS_WRITE_BLOCK_DATA | SMBUS_I2C_BLOCK;
}

pub mod size {
    pub const QUICK: u32 = 0;
    pub const BYTE: u32 = 1;
    pub const BYTE_DATA: u32 = 2;
    pub const WORD_DATA: u32 = 3;
    pub const PROC_CALL: u32 = 4;
    pub const BLOCK_DATA: u32 = 5;
    pub const I2C_BLOCK_BROKEN: u32 = 6;
    pub const BLOCK_PROC_CALL: u32 = 7;
    pub const I2C_BLOCK_DATA: u32 = 8;
}

pub const SMBUS_WRITE: u8 = 0;
pub const SMBUS_READ: u8 = 1;
pub const M_RD: u16 = 0x1;
pub const M_TEN: u16 = 0x10;
pub const M_DMA_SAFE: u16 = 0x200;
pub const M_RECV_LEN: u16 = 0x400;
pub const M_STOP: u16 = 0x8000;
/// The only message flags any caller may pass; everything else (M_REV_DIR_ADDR would turn a read into a write on the wire) is EINVAL.
pub const M_ALLOWED: u16 = M_RD | M_STOP | M_DMA_SAFE;
pub const M_NOSTART: u16 = 0x4000;
pub const CLIENT_PEC: u16 = 0x04;

/// `union i2c_smbus_data`: byte, LE word, or `block[0]` = length followed by up to 32 bytes.
pub type SmbusData = [u8; 34];

/// One raw I2C message; `buf.len()` is the length, for reads it is pre-sized and filled by the adapter.
pub struct Msg { pub addr: u16, pub flags: u16, pub buf: Vec<u8> }

/// What an adapter driver provides. Called with the adapter mutex held and never concurrently.
pub trait Ops: Send + Sync {
    fn functionality(&self) -> u32;
    /// Native SMBus transfer; `EOPNOTSUPP` makes the core emulate over `master_xfer` (when the adapter has `func::I2C`).
    fn smbus_xfer(&self, _addr: u16, _flags: u16, _rw: u8, _cmd: u8, _size: u32, _data: &mut SmbusData) -> i32 { EOPNOTSUPP }
    /// Raw transfer; the number of messages done or -errno.
    fn master_xfer(&self, _msgs: &mut [Msg]) -> i32 { EOPNOTSUPP }
    /// The adapter is going away (kexec/unload): stop touching hardware.
    fn quiesce(&self) {}
}

/// A kernel driver bound to one address of one adapter (ee1004, ...).
pub trait ClientOps: Send + Sync {
    fn eeprom_read(&self, _off: u32, _buf: &mut [u8]) -> i32 { EOPNOTSUPP }
}

struct Client { addr: u16, owner: u32, name: String, ops: Option<Box<dyn ClientOps>> }

/// Who asks: userland through `/dev/i2c-N`, or a kernel client (module) through the kapi.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Origin { User, Kernel }

pub struct Adapter {
    pub nr: u32,
    pub name: String,
    /// An SMBus host whose bus carries DIMM SPDs, the EC and the battery: the always-refused ranges apply.
    pub protect: bool,
    pub owner: u32,
    ops: Box<dyn Ops>,
    lock: Mutex<()>,
    dead: AtomicBool,
    acpi_reserved: AtomicBool,
    io: Mutex<Option<(u16, u16)>>,
    clients: Mutex<Vec<Client>>,
}

static ADAPTERS: Mutex<Vec<Arc<Adapter>>> = Mutex::new(Vec::new());
static NEXT_NR: AtomicU32 = AtomicU32::new(0);
/// `i2c.dev_write=1`: root may write through `/dev/i2c-N` (outside the always-refused ranges).
pub static DEV_WRITE: AtomicBool = AtomicBool::new(false);
/// Adapter added (true) / removed (false): the kernel's `/dev/i2c-N` registration. Set once at boot.
pub type NodeHook = fn(nr: u32, name: &str, added: bool);
static NODE_HOOK: Mutex<Option<NodeHook>> = Mutex::new(None);

// ── policy ────────────────────────────────────────────────────────────────────────────────────

fn spd_range(a: u16) -> bool { (0x50..=0x57).contains(&a) }
fn probe_blocked(a: u16) -> bool { (0x30..=0x37).contains(&a) || (0x50..=0x5F).contains(&a) }

/// The write gate (design section 4). `write` is "this transfer drives data or an address-write onto the wire".
pub fn write_policy(protect: bool, origin: Origin, dev_write: bool, addr: u16, quick: bool) -> i32 {
    if protect {
        // Rule 2, no knob: SPD EEPROMs and the 0x08-0x0B host/alert range are never written.
        if spd_range(addr) || (0x08..=0x0B).contains(&addr) { return EPERM; }
        // Rule 1/5: a kernel client writes only the ee1004 page select.
        if origin == Origin::Kernel && addr != 0x36 && addr != 0x37 { return EPERM; }
    }
    if origin == Origin::User {
        // QUICK is the i2cdetect probe: allowed except where a stray write can latch (SPD page, EEPROM space).
        if quick && !probe_blocked(addr) { return 0; }
        if !dev_write { return EPERM; }
    }
    0
}

/// Policy for an SMBus transfer (`rw` is the SMBus direction bit; PROC_CALL counts as a write).
pub fn smbus_policy(protect: bool, origin: Origin, dev_write: bool, addr: u16, rw: u8, sz: u32) -> i32 {
    let is_write = rw == SMBUS_WRITE || sz == size::PROC_CALL || sz == size::BLOCK_PROC_CALL;
    if !is_write { return 0; }
    write_policy(protect, origin, dev_write, addr, sz == size::QUICK)
}

/// Policy for raw messages: every message without `M_RD` writes. A zero-length message is a QUICK probe.
pub fn msgs_policy(protect: bool, origin: Origin, dev_write: bool, msgs: &[Msg]) -> i32 {
    for m in msgs {
        if m.flags & M_RD != 0 { continue; }
        let r = write_policy(protect, origin, dev_write, m.addr, m.buf.is_empty());
        if r != 0 { return r; }
    }
    0
}

// ── adapter ───────────────────────────────────────────────────────────────────────────────────

impl Adapter {
    pub fn functionality(&self) -> u32 { self.ops.functionality() }
    pub fn is_dead(&self) -> bool { self.dead.load(Ordering::Acquire) }
    /// The firmware (AML) touched this adapter's I/O range: the OS driver stays out until reboot.
    pub fn acpi_reserved(&self) -> bool { self.acpi_reserved.load(Ordering::Acquire) }

    /// Run `f` with the adapter mutex held (a built-in user of the hardware that does not go through `smbus`/`master`).
    pub fn locked<R>(&self, f: impl FnOnce() -> R) -> R { let _g = self.lock.lock(); f() }

    pub fn smbus(&self, origin: Origin, addr: u16, flags: u16, rw: u8, cmd: u8, sz: u32, data: &mut SmbusData) -> i32 {
        if self.is_dead() { return ENODEV; }
        let p = smbus_policy(self.protect, origin, DEV_WRITE.load(Ordering::Relaxed), addr, rw, sz);
        if p != 0 { return p; }
        let _g = self.lock.lock();
        if self.is_dead() { return ENODEV; }
        if self.acpi_reserved() { return EBUSY; }
        let r = self.ops.smbus_xfer(addr, flags, rw, cmd, sz, data);
        if r == EOPNOTSUPP && self.ops.functionality() & func::I2C != 0 {
            return super::smbus::emulate(&*self.ops, addr, flags, rw, cmd, sz, data);
        }
        r
    }

    pub fn master(&self, origin: Origin, msgs: &mut [Msg]) -> i32 {
        if self.is_dead() { return ENODEV; }
        if self.functionality() & func::I2C == 0 { return EOPNOTSUPP; }
        if msgs.iter().any(|m| m.flags & !M_ALLOWED != 0) { return EINVAL; }
        let p = msgs_policy(self.protect, origin, DEV_WRITE.load(Ordering::Relaxed), msgs);
        if p != 0 { return p; }
        let _g = self.lock.lock();
        if self.is_dead() { return ENODEV; }
        if self.acpi_reserved() { return EBUSY; }
        self.ops.master_xfer(msgs)
    }

    pub fn addr_owned(&self, addr: u16) -> bool { self.clients.lock().iter().any(|c| c.addr == addr) }

    pub fn client_register(&self, addr: u16, owner: u32, name: &str, ops: Option<Box<dyn ClientOps>>) -> i32 {
        if self.is_dead() { return ENODEV; }
        let mut g = self.clients.lock();
        if g.iter().any(|c| c.addr == addr) { return EBUSY; }
        g.push(Client { addr, owner, name: String::from(name), ops });
        0
    }
    pub fn client_unregister(&self, addr: u16, owner: u32) -> i32 {
        let mut g = self.clients.lock();
        let n = g.len();
        g.retain(|c| !(c.addr == addr && c.owner == owner));
        if g.len() == n { ENOENT } else { 0 }
    }
    pub fn client_names(&self) -> Vec<(u16, String)> { self.clients.lock().iter().map(|c| (c.addr, c.name.clone())).collect() }
    pub fn client_eeprom_read(&self, addr: u16, off: u32, buf: &mut [u8]) -> i32 {
        let g = self.clients.lock();
        match g.iter().find(|c| c.addr == addr).and_then(|c| c.ops.as_ref()) { Some(o) => o.eeprom_read(off, buf), None => ENODEV }
    }
    /// The I/O range the host controller decodes: AML accesses to it are serialised against `smbus`/`master`.
    pub fn claim_io(&self, base: u16, len: u16) { *self.io.lock() = Some((base, len)); }
}

// ── registry ──────────────────────────────────────────────────────────────────────────────────

/// Register an adapter; returns its number `N` (`/dev/i2c-N`).
pub fn register(name: &str, protect: bool, owner: u32, ops: Box<dyn Ops>) -> Result<u32, i32> {
    let nr = NEXT_NR.fetch_add(1, Ordering::AcqRel);
    let a = Arc::new(Adapter { nr, name: String::from(name), protect, owner, ops, lock: Mutex::new(()),
        dead: AtomicBool::new(false), acpi_reserved: AtomicBool::new(false), io: Mutex::new(None), clients: Mutex::new(Vec::new()) });
    ADAPTERS.lock().push(a);
    let hook = *NODE_HOOK.lock();
    if let Some(h) = hook { h(nr, name, true); }
    Ok(nr)
}

/// Remove an adapter: no new transfer starts, an in-flight one finishes, open `/dev/i2c-N` fds answer ENODEV.
pub fn unregister(nr: u32) -> i32 {
    let a = { let g = ADAPTERS.lock(); match g.iter().find(|a| a.nr == nr) { Some(a) => a.clone(), None => return ENODEV } };
    a.dead.store(true, Ordering::Release);
    let hook = *NODE_HOOK.lock();
    if let Some(h) = hook { h(nr, &a.name, false); }
    { let _drain = a.lock.lock(); }
    a.ops.quiesce();
    a.clients.lock().clear();
    *a.io.lock() = None;
    ADAPTERS.lock().retain(|x| x.nr != nr);
    0
}

pub fn unregister_owner(owner: u32) {
    let nrs: Vec<u32> = ADAPTERS.lock().iter().filter(|a| a.owner == owner && owner != 0).map(|a| a.nr).collect();
    for nr in nrs { unregister(nr); }
    for a in ADAPTERS.lock().iter() { a.clients.lock().retain(|c| c.owner != owner); }
}

pub fn get(nr: u32) -> Option<Arc<Adapter>> {
    ADAPTERS.lock().iter().find(|a| a.nr == nr && !a.is_dead()).cloned()
}

pub fn list() -> Vec<(u32, String)> { ADAPTERS.lock().iter().filter(|a| !a.is_dead()).map(|a| (a.nr, a.name.clone())).collect() }

/// Install the `/dev` hook and replay the adapters registered before it existed.
pub fn set_node_hook(h: NodeHook) {
    *NODE_HOOK.lock() = Some(h);
    for (nr, name) in list() { h(nr, &name, true); }
}

/// AML `SystemIO` access of `[port, port+width/8)`: when an adapter claimed the range, hold its mutex around `f`,
/// mark it firmware-owned and say so once (Linux `i801_acpi_io_handler`).
pub fn io_access<R>(port: u16, f: impl FnOnce() -> R) -> R {
    let hit = ADAPTERS.lock().iter().find(|a| matches!(*a.io.lock(), Some((b, l)) if port >= b && port < b.wrapping_add(l))).cloned();
    match hit {
        Some(a) => {
            let _g = a.lock.lock();
            if !a.acpi_reserved.swap(true, Ordering::AcqRel) {
                super::log(&alloc::format!("i2c-{}: BIOS is accessing SMBus registers (port {:#x}); the OS driver stands down\n", a.nr, port));
            }
            f()
        }
        None => f(),
    }
}
