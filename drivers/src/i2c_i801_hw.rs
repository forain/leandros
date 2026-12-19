//! Intel ICH/PCH SMBus host controller (i801), x86_64, polled. Hardware side only: the SAME source is the built-in
//! (`i2c_i801.rs`) and the loadable module (`modules/i2c-i801`), with `crate::kenv` supplying PCI config access,
//! the busy-wait and the serial log. Register layout and transaction order follow Linux `drivers/i2c/busses/i2c-i801.c`;
//! the safety rules are those of orch design `lapsmbus-pmc.md` section 3.1 / 4:
//!   * every transfer takes the hardware semaphore (read `HST_STS` while `INUSE_STS` is 0) and gives it back
//!     (write `INUSE_STS | STATUS_FLAGS`), so SMM/BIOS users of the same host keep working;
//!   * a host that is busy, or whose HOSTC routes completion to SMI (`SMB_SMI_EN`), or has `I2C_EN` set, is not driven;
//!   * TCOBASE/TCOCTL (the iTCO watchdog) are never touched, HOSTC is written only to set `HST_EN` (restored on quiesce);
//!   * this file never decides what may be written to which address: the i2c core's policy gate does (no data writes
//!     by default, never to 0x50-0x57 / 0x08-0x0B). I2C block WRITE and BLOCK_PROC_CALL are not implemented at all.
//! Linux's probe blacklist is `i801_probe`'s `dmi`/`is_dell` style quirks plus the "PCI id table": here the id table is
//! the only way a host is bound, and only one host is driven.

use crate::kenv::{delay_us, pci, serial_raw};
use alloc::format;
use alloc::string::String;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU8, Ordering};

// errno (negated)
const EIO: i32 = -5;
const ENXIO: i32 = -6;
const EAGAIN: i32 = -11;
const EBUSY: i32 = -16;
const ENODEV: i32 = -19;
const EINVAL: i32 = -22;
const EPROTO: i32 = -71;
const ETIMEDOUT: i32 = -110;
const EOPNOTSUPP: i32 = -95;

/// `I2C_FUNC_*` (Linux i2c.h): QUICK, BYTE, BYTE_DATA, WORD_DATA, PROC_CALL, BLOCK_DATA (r/w), I2C_BLOCK read.
pub const FUNC_BASE: u32 = 0x1_0000 | 0x6_0000 | 0x18_0000 | 0x60_0000 | 0x80_0000 | 0x300_0000 | 0x400_0000;
/// Without the 32-byte buffer there is no block support in this driver.
pub const FUNC_NOBLOCK: u32 = 0x1_0000 | 0x6_0000 | 0x18_0000 | 0x60_0000 | 0x80_0000;

pub const IDS: [u16; 14] = [0x2930, 0x9d23, 0xa123, 0xa2a3, 0x9da3, 0xa323, 0x02a3, 0x06a3, 0x34a3, 0xa0a3, 0x43a3, 0x7aa3, 0x51a3, 0x54a3];

// SMBus protocol sizes (`I2C_SMBUS_*`).
const S_QUICK: u32 = 0;
const S_BYTE: u32 = 1;
const S_BYTE_DATA: u32 = 2;
const S_WORD_DATA: u32 = 3;
const S_PROC_CALL: u32 = 4;
const S_BLOCK_DATA: u32 = 5;
const S_I2C_BLOCK_BROKEN: u32 = 6;
const S_I2C_BLOCK_DATA: u32 = 8;
const RD: u8 = 1;

// PCI config
const PCI_CMD: u16 = 0x04;
const PCI_CMD_IO: u16 = 1;
const SMBBA: u16 = 0x20;
const HOSTC: u16 = 0x40;
const HOSTC_HST_EN: u8 = 1 << 0;
const HOSTC_SMI_EN: u8 = 1 << 1;
const HOSTC_I2C_EN: u8 = 1 << 2;
const HOSTC_SPD_WD: u8 = 1 << 4;

// I/O registers (offset from SMBBA)
const HST_STS: u16 = 0x00;
const HST_CNT: u16 = 0x02;
const HST_CMD: u16 = 0x03;
const XMIT_SLVA: u16 = 0x04;
const HST_D0: u16 = 0x05;
const HST_D1: u16 = 0x06;
const BLOCK_DB: u16 = 0x07;
const AUXSTS: u16 = 0x0C;
const AUXCTL: u16 = 0x0D;
pub const IO_LEN: u16 = 32;

const STS_BUSY: u8 = 1 << 0;
const STS_INTR: u8 = 1 << 1;
const STS_BYTE_DONE: u8 = 1 << 7;
const CNT_LAST_BYTE: u8 = 1 << 5;
const STS_DEV_ERR: u8 = 1 << 2;
const STS_BUS_ERR: u8 = 1 << 3;
const STS_FAILED: u8 = 1 << 4;
const STS_INUSE: u8 = 1 << 6;
/// INTR | DEV_ERR | BUS_ERR | FAILED | BYTE_DONE: the write-1-to-clear flags (not INUSE).
const STATUS_FLAGS: u8 = 0x02 | 0x04 | 0x08 | 0x10 | 0x80;
const CNT_KILL: u8 = 1 << 1;
const CNT_START: u8 = 1 << 6;
const AUXSTS_CRCE: u8 = 1 << 0;
const AUXCTL_E32B: u8 = 1 << 1;

const XACT_QUICK: u8 = 0 << 2;
const XACT_BYTE: u8 = 1 << 2;
const XACT_BYTE_DATA: u8 = 2 << 2;
const XACT_WORD_DATA: u8 = 3 << 2;
const XACT_PROC_CALL: u8 = 4 << 2;
const XACT_BLOCK_DATA: u8 = 5 << 2;
const XACT_I2C_BLOCK: u8 = 6 << 2;

static BASE: AtomicU16 = AtomicU16::new(0);
static BDF: AtomicU32 = AtomicU32::new(0);
static HOSTC_ORIG: AtomicU8 = AtomicU8::new(0);
static HOSTC_CHANGED: AtomicBool = AtomicBool::new(false);
static NO_BLOCK: AtomicBool = AtomicBool::new(false);
/// The 32-byte block buffer (E32B) is used; off for the QEMU ICH9 model, whose I2C block read is byte-by-byte only.
static USE_BUF: AtomicBool = AtomicBool::new(true);
static QUIESCED: AtomicBool = AtomicBool::new(true);
static DEVID: AtomicU16 = AtomicU16::new(0);
static XFERS: AtomicU32 = AtomicU32::new(0);
static ERRS: AtomicU32 = AtomicU32::new(0);

#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn inb(p: u16) -> u8 { let v: u8; core::arch::asm!("in al, dx", out("al") v, in("dx") p, options(nomem, nostack)); v }
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn outb(p: u16, v: u8) { core::arch::asm!("out dx, al", in("dx") p, in("al") v, options(nomem, nostack)); }
#[cfg(not(target_arch = "x86_64"))]
unsafe fn inb(_p: u16) -> u8 { 0xFF }
#[cfg(not(target_arch = "x86_64"))]
unsafe fn outb(_p: u16, _v: u8) {}

fn log(s: &str) { serial_raw(&format!("[i2c-i801] {}\n", s)); }

fn knob<'a>(cmdline: &'a str, key: &str) -> Option<&'a str> {
    cmdline.split_ascii_whitespace().find_map(|t| t.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
}

/// SMBus host I/O base, 0 when no host is driven.
pub fn base() -> u16 { BASE.load(Ordering::Acquire) }
pub fn functionality() -> u32 { if NO_BLOCK.load(Ordering::Relaxed) { FUNC_NOBLOCK } else { FUNC_BASE } }

/// Find and validate a host; on success its registers are ready (I/O decode on, HST_EN set) and `base()` is non-zero.
/// `Err(-errno)` (ENODEV: nothing to drive or refused) leaves the hardware as found.
pub fn probe(cmdline: &str) -> Result<String, i32> {
    if knob(cmdline, "i2c_i801.disable") == Some("1") { return Err(ENODEV); }
    if base() != 0 { return Err(EBUSY); }
    let mut found = None;
    for id in IDS {
        if let Some(d) = pci::find_device(0x8086, id) { found = Some(d); break; }
    }
    let Some(d) = found else { return Err(ENODEV) };
    let f = d.function();
    let (cmd, hostc) = (f.read16(PCI_CMD), f.read8(HOSTC));
    let io = (f.read32(SMBBA) & 0xFFE0) as u16;
    if io == 0 {
        log(&format!("{:04x}: no I/O base assigned (SMBBA 0), not driving", d.device_id));
        return Err(ENODEV);
    }
    if hostc & HOSTC_SMI_EN != 0 {
        log(&format!("{:04x}: HOSTC {:#04x}: SMBus completion is routed to SMI, not driving", d.device_id, hostc));
        return Err(ENODEV);
    }
    if hostc & HOSTC_I2C_EN != 0 {
        log(&format!("{:04x}: HOSTC {:#04x}: I2C_EN is set, not driving", d.device_id, hostc));
        return Err(ENODEV);
    }
    // Same as Linux's pci_enable_device(): the laptop firmware leaves I/O decode off.
    if cmd & PCI_CMD_IO == 0 { f.write16(PCI_CMD, cmd | PCI_CMD_IO); }
    HOSTC_ORIG.store(hostc, Ordering::Relaxed);
    HOSTC_CHANGED.store(false, Ordering::Relaxed);
    if hostc & HOSTC_HST_EN == 0 {
        f.write8(HOSTC, hostc | HOSTC_HST_EN);
        HOSTC_CHANGED.store(true, Ordering::Relaxed);
        log(&format!("{:04x}: enabling the SMBus host (HOSTC {:#04x} -> {:#04x})", d.device_id, hostc, f.read8(HOSTC)));
    }
    // Is the host reachable at all? An absent decode reads all ones.
    let st = unsafe { inb(io + HST_STS) };
    if st == 0xFF {
        log(&format!("{:04x}: I/O {:#x} reads all ones, host not decoding", d.device_id, io));
        restore_hostc(&f);
        return Err(ENODEV);
    }
    // That read took INUSE if it was free; give it back (firmware may hold it, then it stays theirs).
    if st & STS_INUSE == 0 { unsafe { outb(io + HST_STS, STS_INUSE); } }
    NO_BLOCK.store(knob(cmdline, "i2c_i801.block") == Some("0"), Ordering::Relaxed);
    USE_BUF.store(d.device_id != 0x2930, Ordering::Relaxed);
    DEVID.store(d.device_id, Ordering::Relaxed);
    BDF.store((d.bus as u32) << 16 | (d.dev as u32) << 8 | d.func as u32, Ordering::Relaxed);
    BASE.store(io, Ordering::Release);
    QUIESCED.store(false, Ordering::Release);
    Ok(format!("{:04x} at {:02x}:{:02x}.{}: SMBBA {:#06x} HOSTC {:#04x}{} HST_STS {:#04x}{} polled{}",
        d.device_id, d.bus, d.dev, d.func, io, f.read8(HOSTC),
        if f.read8(HOSTC) & HOSTC_SPD_WD != 0 { " (SPD write disable set)" } else { "" },
        st, if st & STS_INUSE != 0 { " (INUSE held by firmware)" } else { "" },
        if NO_BLOCK.load(Ordering::Relaxed) { ", block off" } else { "" }))
}

fn restore_hostc(f: &pci::PciFunction) {
    if HOSTC_CHANGED.swap(false, Ordering::AcqRel) { f.write8(HOSTC, HOSTC_ORIG.load(Ordering::Relaxed)); }
}

/// Stop using the hardware: kill a running transaction of ours, clear status, give the semaphore back, restore HOSTC.
/// Idempotent; called at unload, kexec and shutdown.
pub fn quiesce() {
    if QUIESCED.swap(true, Ordering::AcqRel) { return; }
    let io = base();
    if io == 0 { return; }
    unsafe {
        let st = inb(io + HST_STS);
        if st & STS_BUSY != 0 { outb(io + HST_CNT, inb(io + HST_CNT) | CNT_KILL); delay_us(1000); outb(io + HST_CNT, inb(io + HST_CNT) & !CNT_KILL); }
        outb(io + HST_STS, STATUS_FLAGS | STS_INUSE);
        let a = inb(io + AUXCTL);
        if a & AUXCTL_E32B != 0 { outb(io + AUXCTL, a & !AUXCTL_E32B); }
    }
    let bdf = BDF.load(Ordering::Relaxed);
    let f = pci::PciFunction::new((bdf >> 16) as u8, (bdf >> 8) as u8, bdf as u8);
    restore_hostc(&f);
    BASE.store(0, Ordering::Release);
}

pub fn stats() -> String {
    format!("i2c-i801: device {:04x} base {:#x} polled, transfers {} errors {}\n",
        DEVID.load(Ordering::Relaxed), base(), XFERS.load(Ordering::Relaxed), ERRS.load(Ordering::Relaxed))
}

/// Take the hardware semaphore: reading `HST_STS` with `INUSE_STS` clear sets it. Another owner: back off ~100 ms.
unsafe fn acquire(io: u16) -> Result<u8, i32> {
    for _ in 0..1000 {
        let st = inb(io + HST_STS);
        if st & STS_INUSE == 0 { return Ok(st); }
        delay_us(100);
    }
    Err(EBUSY)
}

unsafe fn release(io: u16) { outb(io + HST_STS, STS_INUSE | STATUS_FLAGS); }

/// Run one prepared transaction (registers set): START, poll for completion, map the error flags, clear them.
unsafe fn transaction(io: u16, xact: u8) -> i32 {
    outb(io + HST_CNT, xact | CNT_START);
    let mut st = 0u8;
    let mut done = false;
    for _ in 0..800 {
        st = inb(io + HST_STS);
        if st & STS_BUSY == 0 { done = true; break; }
        delay_us(250);
    }
    if !done {
        outb(io + HST_CNT, inb(io + HST_CNT) | CNT_KILL);
        delay_us(1000);
        st = inb(io + HST_STS);
        outb(io + HST_CNT, inb(io + HST_CNT) & !CNT_KILL);
        outb(io + HST_STS, STATUS_FLAGS);
        log(&format!("transaction {:#04x} timed out: HST_STS {:#04x} -> {:#04x}, killed", xact, st, inb(io + HST_STS)));
        return ETIMEDOUT;
    }
    // Give the flags a moment to settle after BUSY drops (Linux re-reads once).
    let st = inb(io + HST_STS) | st;
    let r = if st & STS_FAILED != 0 { EIO } else if st & STS_BUS_ERR != 0 { EAGAIN } else if st & STS_DEV_ERR != 0 { ENXIO } else { 0 };
    outb(io + HST_STS, st & STATUS_FLAGS);
    r
}

unsafe fn block_mode(io: u16, on: bool) -> bool {
    let a = inb(io + AUXCTL);
    let n = if on { a | AUXCTL_E32B } else { a & !AUXCTL_E32B };
    if n != a { outb(io + AUXCTL, n); }
    !on || inb(io + AUXCTL) & AUXCTL_E32B != 0
}

/// One SMBus transfer. `d` is the 34-byte `union i2c_smbus_data` (byte, LE word, or `[len, bytes..]`).
pub fn xfer(addr: u16, rw: u8, cmd: u8, size: u32, d: &mut [u8; 34]) -> i32 {
    let io = base();
    if io == 0 || QUIESCED.load(Ordering::Acquire) { return ENODEV; }
    if addr > 0x7f { return EINVAL; }
    let read = rw & 1 == RD;
    // Unsupported shapes first: no hardware access for them.
    let block = matches!(size, S_BLOCK_DATA | S_I2C_BLOCK_BROKEN | S_I2C_BLOCK_DATA);
    if block && NO_BLOCK.load(Ordering::Relaxed) { return EOPNOTSUPP; }
    if (size == S_I2C_BLOCK_BROKEN || size == S_I2C_BLOCK_DATA) && !read { return EOPNOTSUPP; }
    if !matches!(size, S_QUICK | S_BYTE | S_BYTE_DATA | S_WORD_DATA | S_PROC_CALL | S_BLOCK_DATA | S_I2C_BLOCK_BROKEN | S_I2C_BLOCK_DATA) { return EOPNOTSUPP; }
    if size == S_BLOCK_DATA && !read && (d[0] == 0 || d[0] > 32) { return EINVAL; }
    if (size == S_I2C_BLOCK_BROKEN || size == S_I2C_BLOCK_DATA) && (d[0] == 0 || d[0] > 32) { return EINVAL; }
    let r = unsafe {
        let st = match acquire(io) { Ok(s) => s, Err(e) => { ERRS.fetch_add(1, Ordering::Relaxed); return e; } };
        let r = if st & STS_BUSY != 0 {
            EBUSY // a firmware transaction is running: never kill it
        } else {
            access(io, addr, read, cmd, size, d)
        };
        release(io);
        r
    };
    XFERS.fetch_add(1, Ordering::Relaxed);
    if r != 0 { ERRS.fetch_add(1, Ordering::Relaxed); }
    r
}

unsafe fn access(io: u16, addr: u16, read: bool, cmd: u8, size: u32, d: &mut [u8; 34]) -> i32 {
    // Pre-check (Linux i801_check_pre): clear stale flags; if they will not clear, the host is wedged or foreign.
    let st = inb(io + HST_STS);
    if st & STS_BUSY != 0 { return EBUSY; }
    if st & STATUS_FLAGS != 0 {
        outb(io + HST_STS, st & STATUS_FLAGS);
        if inb(io + HST_STS) & STATUS_FLAGS != 0 { return EBUSY; }
    }
    outb(io + AUXSTS, AUXSTS_CRCE);
    let sla = ((addr as u8) << 1) | read as u8;
    match size {
        S_QUICK => {
            outb(io + XMIT_SLVA, sla);
            transaction(io, XACT_QUICK)
        }
        S_BYTE => {
            outb(io + XMIT_SLVA, sla);
            if !read { outb(io + HST_CMD, cmd); }
            let r = transaction(io, XACT_BYTE);
            if r == 0 && read { d[0] = inb(io + HST_D0); }
            r
        }
        S_BYTE_DATA => {
            outb(io + XMIT_SLVA, sla);
            outb(io + HST_CMD, cmd);
            if !read { outb(io + HST_D0, d[0]); }
            let r = transaction(io, XACT_BYTE_DATA);
            if r == 0 && read { d[0] = inb(io + HST_D0); }
            r
        }
        S_WORD_DATA => {
            outb(io + XMIT_SLVA, sla);
            outb(io + HST_CMD, cmd);
            if !read { outb(io + HST_D0, d[0]); outb(io + HST_D1, d[1]); }
            let r = transaction(io, XACT_WORD_DATA);
            if r == 0 && read { d[0] = inb(io + HST_D0); d[1] = inb(io + HST_D1); }
            r
        }
        S_PROC_CALL => {
            outb(io + XMIT_SLVA, (addr as u8) << 1); // write address; the call returns a word
            outb(io + HST_CMD, cmd);
            outb(io + HST_D0, d[0]);
            outb(io + HST_D1, d[1]);
            let r = transaction(io, XACT_PROC_CALL);
            if r == 0 { d[0] = inb(io + HST_D0); d[1] = inb(io + HST_D1); }
            r
        }
        S_BLOCK_DATA | S_I2C_BLOCK_BROKEN | S_I2C_BLOCK_DATA => block_xfer(io, sla, read, cmd, size, d),
        _ => EOPNOTSUPP,
    }
}

/// Poll until `want` (BYTE_DONE / INTR) shows, an error flag shows, or ~200 ms pass.
unsafe fn wait_flag(io: u16, want: u8) -> Result<u8, i32> {
    for _ in 0..4000 {
        let st = inb(io + HST_STS);
        let e = if st & STS_FAILED != 0 { EIO } else if st & STS_BUS_ERR != 0 { EAGAIN } else if st & STS_DEV_ERR != 0 { ENXIO } else { 0 };
        if e != 0 { return Err(e); }
        if st & want != 0 { return Ok(st); }
        delay_us(50);
    }
    Err(ETIMEDOUT)
}

/// Kill a transaction that failed half way and clear its flags (Linux `i801_check_post` error path).
unsafe fn abort(io: u16) {
    outb(io + HST_CNT, inb(io + HST_CNT) | CNT_KILL);
    delay_us(1000);
    outb(io + HST_CNT, inb(io + HST_CNT) & !CNT_KILL);
    outb(io + HST_STS, STATUS_FLAGS);
}

/// Block transfers one byte at a time (Linux `i801_block_transaction_byte_by_byte`): no 32-byte buffer.
unsafe fn block_bytewise(io: u16, sla: u8, read: bool, cmd: u8, size: u32, d: &mut [u8; 34]) -> i32 {
    let i2c = size != S_BLOCK_DATA;
    outb(io + XMIT_SLVA, sla);
    let mut xact = if i2c { XACT_I2C_BLOCK } else { XACT_BLOCK_DATA };
    let mut len: usize;
    if i2c { outb(io + HST_D1, cmd); } else { outb(io + HST_CMD, cmd); }
    if !read {
        len = d[0] as usize;
        outb(io + HST_D0, len as u8);
        outb(io + BLOCK_DB, d[1]);
    } else if i2c {
        len = d[0] as usize; // requested length
        outb(io + HST_D0, len as u8);
    } else {
        len = 32; // corrected from the device's count byte below
    }
    let mut i = 1usize;
    while i <= len {
        if i == len && read { xact |= CNT_LAST_BYTE; }
        outb(io + HST_CNT, xact);
        if i == 1 { outb(io + HST_CNT, inb(io + HST_CNT) | CNT_START); }
        if let Err(e) = wait_flag(io, STS_BYTE_DONE) { abort(io); return e; }
        if i == 1 && read && !i2c {
            len = inb(io + HST_D0) as usize;
            if len == 0 || len > 32 {
                outb(io + HST_STS, STS_BYTE_DONE);
                abort(io);
                return EPROTO;
            }
            d[0] = len as u8;
        }
        if read { d[i] = inb(io + BLOCK_DB); }
        if !read && i + 1 <= len { outb(io + BLOCK_DB, d[i + 1]); }
        outb(io + HST_STS, STS_BYTE_DONE);
        i += 1;
    }
    if let Err(e) = wait_flag(io, STS_INTR) { abort(io); return e; }
    let st = inb(io + HST_STS);
    outb(io + HST_STS, st & STATUS_FLAGS);
    if read && i2c { d[0] = len as u8; }
    0
}

/// Block transfers through the 32-byte buffer (E32B) or, without it, byte by byte. I2C block is read only.
unsafe fn block_xfer(io: u16, sla: u8, read: bool, cmd: u8, size: u32, d: &mut [u8; 34]) -> i32 {
    // Like Linux i801: the 32-byte buffer serves SMBus block transfers only; I2C block reads go byte by byte
    // (on Sunrise Point the buffered I2C block read never completes and leaves the host busy).
    if !USE_BUF.load(Ordering::Relaxed) || size != S_BLOCK_DATA { return block_bytewise(io, sla, read, cmd, size, d); }
    if !block_mode(io, true) { block_mode(io, false); return block_bytewise(io, sla, read, cmd, size, d); }
    let i2c = size != S_BLOCK_DATA;
    outb(io + XMIT_SLVA, sla);
    if i2c {
        outb(io + HST_D1, cmd); // the register offset goes out as the first data byte of the read
        outb(io + HST_D0, d[0]); // requested length
    } else {
        outb(io + HST_CMD, cmd);
    }
    let _ = inb(io + HST_CNT); // reset the buffer index
    if !read {
        let len = d[0] as usize;
        outb(io + HST_D0, len as u8);
        for i in 0..len { outb(io + BLOCK_DB, d[1 + i]); }
    }
    let r = transaction(io, if i2c { XACT_I2C_BLOCK } else { XACT_BLOCK_DATA });
    let mut out = r;
    if r == 0 && read {
        let len = if i2c { d[0] as usize } else { inb(io + HST_D0) as usize };
        if len == 0 || len > 32 { out = EPROTO; } else {
            d[0] = len as u8;
            for i in 0..len { d[1 + i] = inb(io + BLOCK_DB); }
        }
    }
    block_mode(io, false);
    out
}
