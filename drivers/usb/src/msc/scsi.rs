//! SCSI transparent command set on top of Bulk-Only Transport.

use super::bot::{Bot, BotErr, Completion, Data, CSW_FAILED};
use super::transport::{BulkTransport, UsbErr};

/// Largest payload of a single READ/WRITE command.
/// 120 KiB (240 sectors of 512 B): Linux usb-storage's default `max_sectors`
/// for USB 2.0 mass storage, which every stick it supports accepts. Larger
/// commands amortise the per-command BOT overhead (CBW + CSW + device
/// latency) on sequential reads.
pub const MAX_CHUNK_BYTES: usize = 120 * 1024;
/// A command's whole error ladder (retries + reset recovery) gives up after
/// this long; with 5 s per-transfer deadlines a dead device used to keep one
/// request "in flight" for minutes.
pub const LADDER_BUDGET_NS: u64 = 30_000_000_000;
/// The ladder budget for a request issued where the caller may not sleep
/// (see `ScsiDisk::set_atomic_probe`): such a request spins its CPU for the
/// whole ladder, so it gets one 5 s attempt instead of 30 s of retries. The
/// only callers today are the persistent kernel log's final (reboot/power
/// off) and panic flushes.
pub const ATOMIC_LADDER_BUDGET_NS: u64 = 5_000_000_000;
/// How long to wait for a unit to become ready.
pub const READY_TIMEOUT_MS: u32 = 10_000;
const READY_POLL_MS: u32 = 250;

const SK_NO_SENSE: u8 = 0x00;
const SK_RECOVERED_ERROR: u8 = 0x01;
const SK_NOT_READY: u8 = 0x02;
const SK_HARDWARE_ERROR: u8 = 0x04;
const SK_ILLEGAL_REQUEST: u8 = 0x05;
const SK_UNIT_ATTENTION: u8 = 0x06;
const SK_DATA_PROTECT: u8 = 0x07;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MscErr {
    Transport(UsbErr),
    /// Bad CSW or phase error persisted through reset recovery.
    Protocol,
    /// CHECK CONDITION with the decoded sense triple.
    CheckCondition { key: u8, asc: u8, ascq: u8 },
    /// The command failed and REQUEST SENSE did not tell why.
    SenseFailed,
    /// Fewer bytes than requested were transferred.
    ShortTransfer,
    /// No LUN became ready.
    NoDevice,
    /// Sector size other than 512 or 4096.
    UnsupportedSectorSize(u32),
    /// Unit did not become ready within the timeout.
    NotReady,
    /// Buffer length not a multiple of the sector size, or LBA out of range.
    InvalidArg,
    WriteProtected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Sense {
    key: u8,
    asc: u8,
    ascq: u8,
}

/// Decode the answer to REQUEST SENSE after a command that failed, `None` if it
/// is too short to name a reason. A device that names none at all still
/// reported a failure: like Linux usb-storage, that is a hardware error.
fn parse_sense(b: &[u8]) -> Option<Sense> {
    let at = |i: usize| b.get(i).copied().unwrap_or(0);
    let descriptor = matches!(at(0) & 0x7F, 0x72 | 0x73);
    let key = at(if descriptor { 1 } else { 2 });
    if b.len() < 3 { return None; }
    let (asc, ascq) = if descriptor { (at(2), at(3)) } else { (at(12), at(13)) };
    // Fixed format: filemark, end of medium and wrong length are a reason too.
    let flags = if descriptor { 0 } else { key & 0xE0 };
    let key = key & 0x0F;
    if key == SK_NO_SENSE && asc == 0 && ascq == 0 && flags == 0 {
        return Some(Sense { key: SK_HARDWARE_ERROR, asc: 0, ascq: 0 });
    }
    Some(Sense { key, asc, ascq })
}

impl From<Sense> for MscErr {
    fn from(s: Sense) -> Self {
        MscErr::CheckCondition { key: s.key, asc: s.asc, ascq: s.ascq }
    }
}

/// USB bridges that accept the FUA bit and ignore it (Linux `US_FL_BROKEN_FUA`; mainline
/// drivers/usb/storage/unusual_devs.h and unusual_uas.h). VID:PID only, bcdDevice ranges are
/// ignored on purpose: a superfluous SYNCHRONIZE CACHE is safe, a missed quirk is not.
pub const BROKEN_FUA: &[(u16, u16)] = &[
    (0x152d, 0x0567), (0x152d, 0x0578), (0x152d, 0x2566), (0x152d, 0x2567), (0x357d, 0x7788),
];

pub fn broken_fua(vid: u16, pid: u16) -> bool {
    BROKEN_FUA.iter().any(|&(v, p)| v == vid && p == pid)
}

/// UNMAP geometry in logical blocks, all from VPD page B0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unmap {
    /// Most blocks in one command.
    pub max: u32,
    /// Unmap unit, at least 1.
    pub granularity: u32,
    /// First block of the first whole unit.
    pub alignment: u32,
}

/// UNMAP may be used when all of this holds: the logical unit is thin-provisioned (READ CAPACITY(16) LBPME), page B2
/// says it knows UNMAP (LBPU), and page B0 names a maximum and at least one descriptor. Anything short, missing or
/// zero means no UNMAP; `None` also for a page that is not the one asked for.
pub fn unmap_limits(cap16: &[u8], b0: &[u8], b2: &[u8]) -> Option<Unmap> {
    let page = |p: &[u8], code: u8, need: usize| p.len() >= need && p[1] == code
        && u16::from_be_bytes([p[2], p[3]]) as usize + 4 >= need;
    if cap16.len() < 15 || cap16[14] & 0x80 == 0 { return None; }
    if !page(b2, 0xB2, 6) || b2[5] & 0x80 == 0 { return None; }
    if !page(b0, 0xB0, 36) { return None; }
    let be = |o: usize| u32::from_be_bytes([b0[o], b0[o + 1], b0[o + 2], b0[o + 3]]);
    let (max, descs, gran, align) = (be(20), be(24), be(28).max(1), be(32));
    if max < gran || descs == 0 { return None; }
    let alignment = if align & 0x8000_0000 != 0 { (align & 0x7FFF_FFFF) % gran } else { 0 };
    Some(Unmap { max, granularity: gran, alignment })
}

/// (vendor, product, MODE SENSE is never sent, write cache assumed when the device does not tell):
/// Linux `US_FL_ALWAYS_SYNC`, `US_FL_WRITE_CACHE` and `US_FL_NO_WP_DETECT` (unusual_devs.h), without the
/// revision ranges.
const MODE_QUIRKS: &[(u16, u16, bool, bool)] = &[
    (0x0480, 0xd010, true, true), (0x4971, 0x8024, true, true),
    (0x0bc2, 0x2300, false, true), (0x1058, 0x070a, false, true),
    (0x046b, 0xff40, true, false), (0x054c, 0x0010, true, false), (0x059f, 0x0651, true, false),
    (0x071b, 0x3203, true, false), (0x071b, 0x32bb, true, false), (0x0951, 0x1697, true, false),
    (0x0bc2, 0x3332, true, false), (0x0fce, 0xd008, true, false),
];

/// WCE of the caching page (or of the RBC device parameters page) in a MODE SENSE(6) answer. None: no such page.
fn parse_wce(b: &[u8]) -> Option<bool> {
    let len = b.len().min(*b.first()? as usize + 1);
    let mut at = 4 + *b.get(3)? as usize;
    // Header and descriptors, then pages: code, length, data; with SPF set the length is at 2..4.
    while at + 2 < len {
        let (code, spf) = (b[at] & 0x3F, b[at] & 0x40 != 0);
        match code {
            0x08 => return Some(b[at + 2] & 0x04 != 0),
            0x06 => return Some(b[at + 2] & 0x01 == 0), // WCD
            _ => {}
        }
        at += if !spf { 2 + b[at + 1] as usize }
              else if at + 3 < len { 4 + u16::from_be_bytes([b[at + 2], b[at + 3]]) as usize }
              else { return None };
    }
    None
}

pub struct ScsiDisk<T: BulkTransport> {
    bot: Bot<T>,
    delay_ms: fn(u32),
    /// True when the current request may not sleep (shorter ladder budget).
    atomic: fn() -> bool,
    lun: u8,
    sector_size: u32,
    sectors: u64,
    read_only: bool,
    /// INQUIRY RMB: the medium can be taken out (sticks and card readers; not USB hard disks). Linux's sysfs `removable`.
    removable: bool,
    /// Set once the device answered SYNCHRONIZE CACHE with ILLEGAL REQUEST,
    /// NO SENSE or RECOVERED ERROR; the command is not issued again.
    sync_cache_unsupported: bool,
    /// MODE SENSE(6) device-specific parameter DPOFUA (bit 4): the device
    /// honours the FUA bit of READ/WRITE (Linux `sdkp->DPOFUA`). Cleared when
    /// a FUA write is refused with ILLEGAL REQUEST.
    dpofua: bool,
    /// The device has a volatile write cache (Linux `sdkp->WCE`). Without one a flush has nothing to do.
    write_cache: bool,
    /// `MODE_QUIRKS` of this device.
    skip_mode_sense: bool,
    assume_write_cache: bool,
    /// Never use FUA on this device (bridge quirk or `usb-storage.fua=0`).
    no_fua: bool,
    /// Look for UNMAP at `init` (`usb-storage.discard=1`), and what it found.
    want_unmap: bool,
    unmap: Option<Unmap>,
    /// How long `wait_ready` polls a LUN that reports "becoming ready"
    /// (lane usbunplug: a short boot probe, the rest in the background).
    ready_timeout_ms: u32,
    /// Fault knob: TEST UNIT READY answers NOT READY / 04 until this
    /// `platform::now_ns` time (0 = off).
    fault_not_ready_until_ns: u64,
}

impl<T: BulkTransport> ScsiDisk<T> {
    /// `atomic` reports whether the calling context may not sleep; such
    /// requests use `ATOMIC_LADDER_BUDGET_NS`.
    pub fn set_atomic_probe(&mut self, atomic: fn() -> bool) { self.atomic = atomic; }

    /// `delay_ms` blocks the caller for at least the given milliseconds.
    pub fn new(transport: T, delay_ms: fn(u32)) -> Self {
        ScsiDisk { bot: Bot::new(transport), delay_ms, atomic: || false, lun: 0, sector_size: 0, sectors: 0, read_only: false, removable: false, sync_cache_unsupported: false, dpofua: false,
                   // Until the device was asked a flush is sent.
                   write_cache: true, skip_mode_sense: false, assume_write_cache: false, no_fua: false,
                   want_unmap: false, unmap: None,
                   ready_timeout_ms: READY_TIMEOUT_MS, fault_not_ready_until_ns: 0 }
    }

    /// Bound `init`'s wait for a LUN that is becoming ready; `init` then
    /// returns `MscErr::NotReady` and may simply be called again later.
    pub fn set_ready_timeout_ms(&mut self, ms: u32) { self.ready_timeout_ms = ms; }

    /// Fault injection: report "becoming ready" until `until_ns`.
    pub fn set_fault_not_ready_until(&mut self, until_ns: u64) { self.fault_not_ready_until_ns = until_ns; }

    pub fn sector_size(&self) -> u32 {
        self.sector_size
    }
    pub fn capacity_sectors(&self) -> u64 {
        self.sectors
    }
    pub fn removable(&self) -> bool {
        self.removable
    }
    pub fn read_only(&self) -> bool {
        self.read_only
    }
    /// True once SYNCHRONIZE CACHE has been found unusable on this device.
    pub fn sync_cache_unsupported(&self) -> bool {
        self.sync_cache_unsupported
    }
    /// A completed write may still sit in a cache that `flush` can commit.
    /// False without a write cache, for a write-protected medium, and once the device refused
    /// SYNCHRONIZE CACHE: nothing can commit a cache then, so the device
    /// counts as write-through, as Linux assumes for USB disks ("Assuming
    /// drive cache: write through").
    pub fn has_volatile_cache(&self) -> bool {
        self.write_cache && !self.read_only && !self.sync_cache_unsupported
    }
    /// True when the device has a volatile write cache, so that [`ScsiDisk::flush`] sends a command.
    pub fn write_cache(&self) -> bool {
        self.write_cache
    }
    /// Tell which device this is, for `MODE_QUIRKS`; call before `init`.
    pub fn set_ids(&mut self, vid: u16, pid: u16) {
        if let Some(&(_, _, skip, wce)) = MODE_QUIRKS.iter().find(|q| (q.0, q.1) == (vid, pid)) {
            (self.skip_mode_sense, self.assume_write_cache) = (skip, wce);
        }
    }
    /// True when WRITE commands may carry the FUA bit (device reported DPOFUA
    /// and has not refused it since).
    pub fn supports_fua(&self) -> bool {
        self.dpofua
    }
    /// Forbid FUA on this device (Linux `US_FL_BROKEN_FUA`); call before `init`.
    pub fn set_no_fua(&mut self, v: bool) {
        self.no_fua = v;
        if v { self.dpofua = false; }
    }
    /// Ask the device for UNMAP support in `init`. Off by default, as in Linux, whose usb-storage reads no VPD pages
    /// because some sticks fail on them; there an administrator sets `provisioning_mode`.
    pub fn set_want_unmap(&mut self, v: bool) { self.want_unmap = v; }
    pub fn unmap(&self) -> Option<Unmap> { self.unmap }
    pub fn lun(&self) -> u8 {
        self.lun
    }
    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.bot.transport
    }

    // ---- command plumbing -------------------------------------------------

    fn map_bot(e: BotErr) -> MscErr {
        match e {
            BotErr::Transport(u) => MscErr::Transport(u),
            BotErr::BadCsw | BotErr::Phase => MscErr::Protocol,
        }
    }

    fn request_sense(&mut self) -> Result<Sense, MscErr> {
        let mut buf = [0u8; 18];
        let cdb = [0x03, 0, 0, 0, 18, 0];
        let c = self.bot.execute(self.lun, &cdb, Data::In(&mut buf)).map_err(Self::map_bot)?;
        if c.status != 0 { return Err(MscErr::SenseFailed); }
        // Not the residue: devices that count it wrong are common, and what
        // such a device pads with zeros names no reason anyway.
        parse_sense(&buf[..c.transferred.min(18)]).ok_or(MscErr::SenseFailed)
    }

    /// One attempt. CHECK CONDITION is resolved to `Err(CheckCondition)` via
    /// REQUEST SENSE.
    fn once(&mut self, cdb: &[u8], mut data: Data<'_>) -> Result<Completion, MscErr> {
        let c = self.bot.execute(self.lun, cdb, data.reborrow()).map_err(Self::map_bot)?;
        if c.status == CSW_FAILED {
            let s = self.request_sense()?;
            return Err(s.into());
        }
        Ok(c)
    }

    fn retryable(e: &MscErr) -> bool {
        match e {
            MscErr::Transport(UsbErr::Disconnected) => false,
            MscErr::CheckCondition { key, .. } => *key != SK_ILLEGAL_REQUEST && *key != SK_DATA_PROTECT,
            MscErr::InvalidArg | MscErr::WriteProtected | MscErr::UnsupportedSectorSize(_) => false,
            _ => true,
        }
    }

    /// SYNCHRONIZE CACHE did its work, though the device flags something: RECOVERED ERROR, or NO SENSE
    /// with a further code.
    fn sync_done(e: &MscErr) -> bool {
        matches!(e, MscErr::CheckCondition { key: SK_NO_SENSE | SK_RECOVERED_ERROR, .. })
    }

    /// Error ladder: 3 attempts, then reset recovery, then 3 more.
    /// With `exact`, a data stage shorter than the buffer counts as failure.
    fn run(&mut self, cdb: &[u8], mut data: Data<'_>, exact: bool) -> Result<Completion, MscErr> {
        let want = match &data {
            Data::None => 0,
            Data::In(b) => b.len(),
            Data::Out(b) => b.len(),
        };
        // Lane loginhang: every failed attempt, the reset recovery and the
        // final outcome are logged (they used to be silent until the whole
        // ladder — up to 6 attempts of 3 transfers with a 5 s deadline each,
        // plus resets — had run out, i.e. minutes of a "hung" disk with nothing
        // on screen), and the ladder gives up once `LADDER_BUDGET_NS` has
        // passed, so a dead device turns into EIO in bounded time.
        let t0 = crate::platform::now_ns();
        let ms = |t: u64| crate::platform::now_ns().saturating_sub(t) / 1_000_000;
        let mut last = MscErr::Protocol;
        let mut attempt = 0u32;
        let budget = if (self.atomic)() { ATOMIC_LADDER_BUDGET_NS } else { LADDER_BUDGET_NS };
        for round in 0..2 {
            for _ in 0..3 {
                attempt += 1;
                match self.once(cdb, data.reborrow()) {
                    Ok(c) if exact && (c.transferred != want || c.residue != 0) => {
                        last = MscErr::ShortTransfer;
                    }
                    Ok(c) => {
                        if attempt > 1 {
                            crate::usb_log!("[USB-MSC] lun {} cmd {:#04x}: succeeded on attempt {} after {} ms\n",
                                            self.lun, cdb[0], attempt, ms(t0));
                        }
                        return Ok(c);
                    }
                    Err(e) => {
                        if !Self::retryable(&e) || cdb[0] == 0x35 && Self::sync_done(&e) {
                            return Err(e);
                        }
                        last = e;
                    }
                }
                crate::usb_log!("[USB-MSC] lun {} cmd {:#04x} lba-cdb {:02x?}: attempt {} failed: {:?} ({} ms into the command)\n",
                                self.lun, cdb[0], &cdb[1..cdb.len().min(10)], attempt, last, ms(t0));
                if crate::platform::now_ns().saturating_sub(t0) >= budget {
                    crate::usb_log!("[USB-MSC] lun {} cmd {:#04x}: giving up after {} ms: {:?}\n",
                                    self.lun, cdb[0], ms(t0), last);
                    return Err(last);
                }
                // Back off before the next try (50, 100, 200, 400, 800 ms):
                // a stick that timed out is usually busy (a merge, a
                // wear-levelling pass), and hammering it with CBWs only
                // lengthens the stall. `delay_ms` parks the task, or does
                // nothing where the caller may not sleep.
                (self.delay_ms)(50u32 << (attempt - 1).min(4));
            }
            if round == 0 {
                crate::usb_log!("[USB-MSC] lun {}: Bulk-Only reset recovery after 3 failed attempts ({} ms)\n",
                                self.lun, ms(t0));
                if let Err(e) = self.bot.reset_recovery() {
                    crate::usb_log!("[USB-MSC] lun {}: reset recovery failed: {:?}; giving up after {} ms\n",
                                    self.lun, e, ms(t0));
                    return Err(last);
                }
            }
        }
        crate::usb_log!("[USB-MSC] lun {} cmd {:#04x}: failed after {} attempts, {} ms: {:?}\n",
                        self.lun, cdb[0], attempt, ms(t0), last);
        Err(last)
    }

    // ---- initialisation ---------------------------------------------------

    /// Probe LUNs and bring the first ready one online.
    pub fn init(&mut self) -> Result<(), MscErr> {
        let max_lun = self.bot.max_lun();
        let mut last = MscErr::NoDevice;
        let mut not_ready = false;
        for lun in 0..=max_lun {
            self.lun = lun;
            match self.init_lun() {
                Ok(()) => return Ok(()),
                Err(e @ MscErr::Transport(UsbErr::Disconnected)) => return Err(e),
                Err(e @ MscErr::UnsupportedSectorSize(_)) => last = e,
                Err(MscErr::NotReady) => not_ready = true,
                Err(_) => {}
            }
        }
        // No LUN usable now, but one is still spinning up: worth a retry.
        Err(if not_ready { MscErr::NotReady } else { last })
    }

    fn init_lun(&mut self) -> Result<(), MscErr> {
        // INQUIRY
        let mut inq = [0u8; 36];
        let c = self.run(&[0x12, 0, 0, 0, 36, 0], Data::In(&mut inq), false)?;
        if c.transferred < 1 {
            return Err(MscErr::ShortTransfer);
        }
        // Qualifier != 0: no device on this LUN. Type: direct access / RBC, or a CD/DVD drive, which is read
        // as a read-only disk with 2048-byte sectors (READ(10) and READ CAPACITY(10) are the same commands).
        if inq[0] >> 5 != 0 || !matches!(inq[0] & 0x1F, 0x00 | 0x05 | 0x0E) {
            return Err(MscErr::NoDevice);
        }
        self.removable = c.transferred >= 2 && inq[1] & 0x80 != 0;
        let optical = inq[0] & 0x1F == 0x05;

        self.wait_ready()?;
        self.read_capacity()?;
        if optical != (self.sector_size == 2048) {
            return Err(MscErr::UnsupportedSectorSize(self.sector_size));
        }
        if optical {
            // No mode pages are asked: nothing is ever written, so neither the cache nor the write protection matter.
            self.read_only = true;
            self.write_cache = false;
            self.dpofua = false;
            self.unmap = None;
            return Ok(());
        }
        // Reduced block commands: such a device is not asked for its cache (as in Linux usb-storage).
        self.probe_modes(inq[0] & 0x1F == 0x0E);
        // SPC-3 or later only: older devices have none of these pages.
        let modern = c.transferred >= 3 && inq[2] >= 5;
        self.unmap = if self.want_unmap && modern && !self.read_only { self.probe_unmap() } else { None };
        Ok(())
    }

    fn wait_ready(&mut self) -> Result<(), MscErr> {
        let mut waited = 0u32;
        let mut xfer_fail = 0u32;
        loop {
            let faulted = self.fault_not_ready_until_ns != 0
                && crate::platform::now_ns() < self.fault_not_ready_until_ns;
            let r = if faulted {
                Err(MscErr::CheckCondition { key: SK_NOT_READY, asc: 0x04, ascq: 0x01 })
            } else {
                self.once(&[0u8; 6], Data::None)
            };
            match r {
                Ok(_) => return Ok(()),
                Err(MscErr::CheckCondition { key, asc, .. })
                    if key == SK_UNIT_ATTENTION || (key == SK_NOT_READY && asc == 0x04) =>
                {
                    // 06/28, 06/29, 02/04/xx: retry after a delay.
                }
                Err(e @ MscErr::CheckCondition { .. }) => return Err(e),
                Err(e @ MscErr::Transport(UsbErr::Disconnected)) => return Err(e),
                Err(e) => {
                    xfer_fail += 1;
                    if xfer_fail >= 3 {
                        return Err(e);
                    }
                    let _ = self.bot.reset_recovery();
                }
            }
            if waited >= self.ready_timeout_ms {
                return Err(MscErr::NotReady);
            }
            (self.delay_ms)(READY_POLL_MS);
            waited += READY_POLL_MS;
        }
    }

    fn read_capacity(&mut self) -> Result<(), MscErr> {
        let mut r = [0u8; 8];
        self.run(&[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0], Data::In(&mut r), true)?;
        let last = u32::from_be_bytes([r[0], r[1], r[2], r[3]]);
        let mut bs = u32::from_be_bytes([r[4], r[5], r[6], r[7]]);
        let mut sectors = last as u64 + 1;
        if last == 0xFFFF_FFFF {
            let mut r16 = [0u8; 32];
            let mut cdb = [0u8; 16];
            cdb[0] = 0x9E;
            cdb[1] = 0x10;
            cdb[10..14].copy_from_slice(&32u32.to_be_bytes());
            let c = self.run(&cdb, Data::In(&mut r16), false)?;
            if c.transferred < 12 {
                return Err(MscErr::ShortTransfer);
            }
            let l = u64::from_be_bytes([r16[0], r16[1], r16[2], r16[3], r16[4], r16[5], r16[6], r16[7]]);
            bs = u32::from_be_bytes([r16[8], r16[9], r16[10], r16[11]]);
            sectors = l.checked_add(1).ok_or(MscErr::InvalidArg)?;
        }
        if bs != 512 && bs != 2048 && bs != 4096 {
            return Err(MscErr::UnsupportedSectorSize(bs));
        }
        self.sector_size = bs;
        self.sectors = sectors;
        Ok(())
    }

    /// One optional query, one attempt; a failed transfer is cleaned up so the next command finds working pipes.
    fn query(&mut self, cdb: &[u8], buf: &mut [u8]) -> Option<usize> {
        match self.once(cdb, Data::In(buf)) {
            Ok(c) => Some(c.transferred),
            Err(MscErr::Transport(_) | MscErr::Protocol) => { let _ = self.bot.reset_recovery(); None }
            Err(_) => None,
        }
    }

    fn vpd(&mut self, page: u8, buf: &mut [u8]) -> Option<usize> {
        let n = buf.len() as u8;
        self.query(&[0x12, 1, page, 0, n, 0], buf)
    }

    fn probe_unmap(&mut self) -> Option<Unmap> {
        let mut cdb = [0u8; 16];
        cdb[0] = 0x9E;
        cdb[1] = 0x10;
        cdb[13] = 32;
        let mut cap = [0u8; 32];
        let ncap = self.query(&cdb, &mut cap)?.min(32);
        if ncap < 15 || cap[14] & 0x80 == 0 { return None; }
        // Page 0 lists the pages: the others are asked for only when they are in it.
        let mut list = [0u8; 64];
        let n = self.vpd(0, &mut list)?.min(64);
        if n < 4 || list[1] != 0 { return None; }
        let end = (4 + u16::from_be_bytes([list[2], list[3]]) as usize).min(n);
        if !list[4..end.max(4)].contains(&0xB0) || !list[4..end.max(4)].contains(&0xB2) { return None; }
        let (mut b0, mut b2) = ([0u8; 64], [0u8; 8]);
        let n0 = self.vpd(0xB0, &mut b0)?.min(64);
        let n2 = self.vpd(0xB2, &mut b2)?.min(8);
        unmap_limits(&cap[..ncap], &b0[..n0], &b2[..n2])
    }

    /// Write protection, FUA and the write cache, from MODE SENSE(6) for all pages. 192 bytes is what Windows and
    /// Linux ask for: many devices answer no other length. Single attempts: a device that does not answer is
    /// writable. One that does not say whether it caches writes has no cache, as in Linux ("assuming drive
    /// cache: write through"): such sticks take seconds over a flush, or fail it.
    fn probe_modes(&mut self, rbc: bool) {
        let mut r = [0u8; 192];
        let mut n = 0;
        if !self.skip_mode_sense {
            n = self.mode_sense(&mut r);
            if n < 3 { n = self.mode_sense(&mut r[..4]); }
        }
        let wp = n >= 3 && r[2] & 0x80 != 0;
        let wce = if rbc { None } else { parse_wce(&r[..n]) };
        self.read_only = wp;
        self.write_cache = wce.unwrap_or(self.assume_write_cache) && !wp;
        // Without a cache every write is on the medium when its command completes.
        self.dpofua = self.write_cache && n >= 3 && r[2] & 0x10 != 0 && !self.no_fua;
        crate::usb_log!("[USB-MSC] lun {}: {}drive cache: write {}\n", self.lun,
                        if wce.is_none() { "assuming " } else { "" }, if self.write_cache { "back" } else { "through" });
    }

    /// MODE SENSE(6), all pages, current values: the length of the answer, 0 for none.
    fn mode_sense(&mut self, r: &mut [u8]) -> usize {
        let cdb = [0x1A, 0, 0x3F, 0, r.len() as u8, 0];
        // After a transport error BOT already recovered in the paths that need it.
        self.once(&cdb, Data::In(r)).map_or(0, |c| c.transferred)
    }

    // ---- I/O --------------------------------------------------------------

    fn rw_cdb(write: bool, lba: u64, count: u32) -> ([u8; 16], usize) {
        let mut cdb = [0u8; 16];
        if lba + count as u64 > 0xFFFF_FFFF {
            cdb[0] = if write { 0x8A } else { 0x88 };
            cdb[2..10].copy_from_slice(&lba.to_be_bytes());
            cdb[10..14].copy_from_slice(&count.to_be_bytes());
            (cdb, 16)
        } else {
            cdb[0] = if write { 0x2A } else { 0x28 };
            cdb[2..6].copy_from_slice(&(lba as u32).to_be_bytes());
            cdb[7..9].copy_from_slice(&(count as u16).to_be_bytes());
            (cdb, 10)
        }
    }

    fn check_range(&self, lba: u64, len: usize) -> Result<u64, MscErr> {
        if self.sector_size == 0 || len % self.sector_size as usize != 0 {
            return Err(MscErr::InvalidArg);
        }
        let count = (len / self.sector_size as usize) as u64;
        match lba.checked_add(count) {
            Some(end) if end <= self.sectors => Ok(count),
            _ => Err(MscErr::InvalidArg),
        }
    }

    pub fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), MscErr> {
        let total = self.check_range(lba, buf.len())?;
        let per = (MAX_CHUNK_BYTES / self.sector_size as usize) as u64;
        let ss = self.sector_size as usize;
        let mut done = 0u64;
        while done < total {
            let n = per.min(total - done);
            let (cdb, len) = Self::rw_cdb(false, lba + done, n as u32);
            let off = done as usize * ss;
            let chunk = &mut buf[off..off + n as usize * ss];
            self.run(&cdb[..len], Data::In(chunk), true)?;
            done += n;
        }
        Ok(())
    }

    pub fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), MscErr> {
        self.write_sectors_fua(lba, buf, false)
    }

    /// Write; with `fua` and DPOFUA the WRITE commands carry the FUA bit
    /// (byte 1 bit 3), so the data is on the medium when the command
    /// completes. A device that refuses the bit (ILLEGAL REQUEST) loses
    /// `supports_fua` and the write is redone plain: the caller (which sees
    /// `supports_fua` false afterwards) flushes instead.
    pub fn write_sectors_fua(&mut self, lba: u64, buf: &[u8], fua: bool) -> Result<(), MscErr> {
        if self.read_only {
            return Err(MscErr::WriteProtected);
        }
        let total = self.check_range(lba, buf.len())?;
        let per = (MAX_CHUNK_BYTES / self.sector_size as usize) as u64;
        let ss = self.sector_size as usize;
        let mut done = 0u64;
        while done < total {
            let n = per.min(total - done);
            let (mut cdb, len) = Self::rw_cdb(true, lba + done, n as u32);
            let off = done as usize * ss;
            let chunk = &buf[off..off + n as usize * ss];
            if fua && self.dpofua {
                cdb[1] |= 0x08;
                match self.run(&cdb[..len], Data::Out(chunk), true) {
                    // Invalid field in CDB: the device refuses the FUA bit.
                    Err(MscErr::CheckCondition { key: SK_ILLEGAL_REQUEST, asc: 0x24, .. }) => {
                        self.dpofua = false;
                        cdb[1] &= !0x08;
                        self.run(&cdb[..len], Data::Out(chunk), true)?;
                    }
                    // The whole error ladder failed on a FUA write: stop using FUA on
                    // this device and redo the chunk plain once (the caller flushes).
                    Err(_) => {
                        self.dpofua = false;
                        cdb[1] &= !0x08;
                        self.run(&cdb[..len], Data::Out(chunk), true)?;
                    }
                    Ok(_) => {}
                }
            } else {
                self.run(&cdb[..len], Data::Out(chunk), true)?;
            }
            done += n;
        }
        Ok(())
    }

    /// A command without data; UNIT ATTENTION (it says what happened before) is asked away.
    fn plain(&mut self, cdb: &[u8; 6]) -> Result<(), MscErr> {
        let mut left = 3;
        loop {
            match self.once(cdb, Data::None) {
                Ok(_) => return Ok(()),
                Err(MscErr::CheckCondition { key: SK_UNIT_ATTENTION, .. }) if left > 0 => left -= 1,
                Err(e) => return Err(e),
            }
        }
    }

    /// START STOP UNIT. `op` is the low bits of byte 4 as in Linux's `scsi_send_start_stop`: 0 stops the drive, 1 starts it,
    /// 2 ejects the medium (LoEj), 3 loads it. The write cache is flushed before a stop, and a flush that fails stops
    /// nothing. True: the medium has left (after an eject; many sticks accept the command and keep it).
    pub fn start_stop(&mut self, op: u8) -> Result<bool, MscErr> {
        if op & 1 == 0 && !self.read_only { self.flush()?; }
        let saved = self.bot.timeout_ms;
        self.bot.timeout_ms = 30_000;
        let r = self.plain(&[0x1B, 0, 0, 0, op & 3, 0]);
        self.bot.timeout_ms = saved;
        r?;
        if op & 3 != 2 { return Ok(false); }
        // MEDIUM NOT PRESENT, or LOGICAL UNIT NOT READY, INITIALIZING COMMAND REQUIRED (stopped).
        Ok(matches!(self.plain(&[0; 6]),
            Err(MscErr::CheckCondition { key: SK_NOT_READY, asc: 0x3A, .. } | MscErr::CheckCondition { key: SK_NOT_READY, asc: 0x04, ascq: 0x02 })))
    }

    /// SYNCHRONIZE CACHE(10), if the device has a write cache. Many USB sticks answer it with ILLEGAL REQUEST:
    /// they do not have the command, so it counts as success, is not issued
    /// again on this device, and `has_volatile_cache` is false from then on.
    /// CHECK CONDITION with NO SENSE or RECOVERED ERROR says that this one
    /// flush was carried out; it says nothing about the next, which is issued
    /// as ever.
    pub fn flush(&mut self) -> Result<(), MscErr> {
        if !self.write_cache || self.sync_cache_unsupported {
            return Ok(());
        }
        let saved = self.bot.timeout_ms;
        self.bot.timeout_ms = 30_000;
        let mut cdb = [0u8; 10];
        cdb[0] = 0x35;
        let r = self.run(&cdb, Data::None, false);
        self.bot.timeout_ms = saved;
        match r {
            Ok(_) => Ok(()),
            Err(e) if Self::sync_done(&e) => Ok(()),
            Err(MscErr::CheckCondition { key: SK_ILLEGAL_REQUEST, .. }) => {
                self.sync_cache_unsupported = true;
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// UNMAP `count` blocks from `lba`: whole units and at most `Unmap::max` blocks (the caller cuts the range).
    /// `Ok(false)`: the device has no UNMAP, or refused it, and none is sent any more.
    pub fn unmap_blocks(&mut self, lba: u64, count: u32) -> Result<bool, MscErr> {
        let Some(u) = self.unmap else { return Ok(false) };
        if self.read_only { return Err(MscErr::WriteProtected); }
        if count == 0 || count > u.max || lba.checked_add(count as u64).map_or(true, |e| e > self.sectors) {
            return Err(MscErr::InvalidArg);
        }
        let mut p = [0u8; 24];
        p[1] = 22; // bytes that follow this field
        p[3] = 16; // one block descriptor
        p[8..16].copy_from_slice(&lba.to_be_bytes());
        p[16..20].copy_from_slice(&count.to_be_bytes());
        let mut cdb = [0u8; 10];
        cdb[0] = 0x42;
        cdb[8] = p.len() as u8;
        let saved = self.bot.timeout_ms;
        self.bot.timeout_ms = 30_000;
        let r = self.run(&cdb, Data::Out(&p), true);
        self.bot.timeout_ms = saved;
        match r {
            Ok(_) => Ok(true),
            Err(MscErr::CheckCondition { key: SK_ILLEGAL_REQUEST, .. }) => { self.unmap = None; Ok(false) }
            Err(e) => Err(e),
        }
    }
}
