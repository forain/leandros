use crate::msc::bot::{Bot, BotErr, Data, CSW_SIG};
use crate::msc::scsi::{broken_fua, MscErr, ScsiDisk};
use crate::msc::transport::{BulkTransport, UsbErr};
use std::collections::HashMap;

#[derive(Default)]
struct Faults {
    stall_data: bool,
    stall_csw: bool,
    bad_sig: bool,
    tag_mismatch: bool,
    phase_error: bool,
    short_read: bool,
    /// Number of upcoming TURs answered with UNIT ATTENTION 06/29/00.
    ua_turs: u32,
    /// Number of upcoming TURs answered with NOT READY 02/04/01.
    not_ready_turs: u32,
    /// Next READ/WRITE answers CHECK CONDITION (03/11/00 medium error).
    check_once: bool,
    /// Every TUR is NOT READY forever.
    never_ready: bool,
    max_lun_stall: bool,
    /// SYNCHRONIZE CACHE answers CHECK CONDITION with this sense key.
    sync_key: Option<u8>,
    /// Additional sense code that goes with `sync_key`.
    sync_asc: u8,
    /// How REQUEST SENSE answers.
    sense_reply: SenseReply,
    modes: Modes,
    /// START STOP UNIT: the drive accepts LoEj and keeps the medium.
    keeps_medium: bool,
    /// START STOP UNIT answers CHECK CONDITION with this sense key.
    stop_key: Option<u8>,
}

#[derive(Default, Clone, Copy, PartialEq)]
enum SenseReply {
    #[default]
    Fixed,
    Descriptor,
    /// The command itself fails.
    Refused,
    /// This many bytes, then the end of the data stage.
    Short(usize),
    /// This many bytes, then zeros up to 18.
    Padded(usize),
}

/// What MODE SENSE(6) for all pages answers after the header.
#[derive(Default, Clone, Copy, PartialEq)]
enum Modes {
    /// Another page, then a caching page with WCE.
    #[default]
    WriteBack,
    /// A caching page without WCE.
    WriteThrough,
    /// The header and a page that says nothing about a cache.
    NoCachePage,
    /// As `WriteBack`, but only 4 bytes are ever sent.
    HeaderOnly,
    /// ILLEGAL REQUEST.
    Refused,
}

enum Stage {
    Idle,
    DataIn(Vec<u8>),
    DataOut { need: usize, lba: u64 },
    Unmap,
    Csw { residue: u32, status: u8 },
}

struct Mock {
    ss: usize,
    sectors: u64,
    store: HashMap<u64, Vec<u8>>,
    wp: bool,
    /// MODE SENSE reports DPOFUA; `fua_reject`: WRITE with FUA gets ILLEGAL REQUEST.
    dpofua: bool,
    fua_reject: bool,
    fua_asc: u8,
    fua_writes: u32,
    plain_writes: u32,
    /// INQUIRY says that the medium is removable.
    rmb: bool,
    /// INQUIRY peripheral device type.
    dtype: u8,
    ejected: bool,
    /// Byte 4 of every START STOP UNIT.
    stops: Vec<u8>,
    max_lun: u8,
    /// LUN 0 has no medium when `max_lun > 0`.
    lun0_empty: bool,
    cap10_saturates: bool,
    /// INQUIRY version, LBPME, and VPD pages B0 `(max, descriptors, granularity, raw alignment)` and B2 LBPU.
    ver: u8,
    lbpme: bool,
    b0: Option<(u32, u32, u32, u32)>,
    lbpu: bool,
    unmap_reject: bool,
    unmaps: Vec<(u64, u32)>,
    f: Faults,
    stage: Stage,
    sense: [u8; 3],
    tag: u32,
    lun: u8,
    // observations
    resets: u32,
    clears_in: u32,
    clears_out: u32,
    halted_in: bool,
    halted_out: bool,
    cmds: Vec<u8>,
    max_rw_bytes: usize,
    /// Host will attempt a data stage the device refuses (failed command).
    skip_data: Option<bool>,
}

impl Mock {
    fn new(ss: usize, sectors: u64) -> Self {
        Mock {
            ss, sectors, store: HashMap::new(), wp: false, dpofua: false, fua_reject: false, fua_asc: 0x24, fua_writes: 0, plain_writes: 0, rmb: false, dtype: 0, ejected: false, stops: Vec::new(), max_lun: 0, lun0_empty: false,
            cap10_saturates: false, ver: 0, lbpme: false, b0: None, lbpu: false, unmap_reject: false, unmaps: vec![], f: Faults::default(), stage: Stage::Idle, sense: [0; 3],
            tag: 0, lun: 0, resets: 0, clears_in: 0, clears_out: 0, halted_in: false,
            halted_out: false, cmds: vec![], max_rw_bytes: 0, skip_data: None,
        }
    }

    fn pattern(lba: u64, ss: usize) -> Vec<u8> {
        (0..ss).map(|i| (lba as usize).wrapping_mul(31).wrapping_add(i) as u8).collect()
    }

    fn sector(&self, lba: u64) -> Vec<u8> {
        self.store.get(&lba).cloned().unwrap_or_else(|| Self::pattern(lba, self.ss))
    }

    fn check(&mut self, key: u8, asc: u8, ascq: u8) -> Stage {
        self.sense = [key, asc, ascq];
        Stage::Csw { residue: 0, status: 1 }
    }

    fn on_cbw(&mut self, cbw: &[u8]) {
        assert_eq!(cbw.len(), 31);
        assert_eq!(&cbw[0..4], b"USBC");
        self.tag = u32::from_le_bytes(cbw[4..8].try_into().unwrap());
        let dlen = u32::from_le_bytes(cbw[8..12].try_into().unwrap()) as usize;
        let flags = cbw[12];
        self.lun = cbw[13];
        self.skip_data = None;
        let cbl = cbw[14] as usize;
        assert!((1..=16).contains(&cbl));
        let cdb = &cbw[15..15 + cbl];
        let op = cdb[0];
        self.cmds.push(op);
        let lba10 = || u32::from_be_bytes(cdb[2..6].try_into().unwrap()) as u64;
        let lba16 = || u64::from_be_bytes(cdb[2..10].try_into().unwrap());

        self.stage = match op {
            0x00 => {
                if self.f.ua_turs > 0 {
                    self.f.ua_turs -= 1;
                    self.check(6, 0x29, 0)
                } else if self.ejected {
                    self.check(2, 0x3A, 0)
                } else if self.f.not_ready_turs > 0 || self.f.never_ready {
                    self.f.not_ready_turs = self.f.not_ready_turs.saturating_sub(1);
                    self.check(2, 0x04, 0x01)
                } else if self.max_lun > 0 && self.lun == 0 && self.lun0_empty {
                    self.check(2, 0x3A, 0)
                } else {
                    Stage::Csw { residue: 0, status: 0 }
                }
            }
            0x03 => {
                let mut s = vec![0u8; 18];
                s[0] = 0x70;
                s[2] = self.sense[0];
                s[7] = 10;
                s[12] = self.sense[1];
                s[13] = self.sense[2];
                if self.f.sense_reply == SenseReply::Descriptor {
                    s = vec![0x72, self.sense[0], self.sense[1], self.sense[2], 0, 0, 0, 0];
                }
                self.sense = [0; 3];
                if let SenseReply::Short(n) | SenseReply::Padded(n) = self.f.sense_reply { s.truncate(n); }
                s.truncate(dlen);
                match self.f.sense_reply {
                    SenseReply::Refused => Stage::Csw { residue: dlen as u32, status: 1 },
                    SenseReply::Padded(n) => { s.truncate(n); s.resize(dlen, 0); Stage::DataIn(s) }
                    _ => Stage::DataIn(s),
                }
            }
            0x12 if cdb[1] & 1 != 0 => {
                let d = match (cdb[2], self.b0) {
                    (0, Some(_)) => Some(vec![0, 0, 0, 3, 0, 0xB0, 0xB2]),
                    (0, None) => Some(vec![0, 0, 0, 1, 0]),
                    (0xB0, Some((max, descs, gran, align))) => {
                        let mut d = vec![0u8; 64];
                        (d[1], d[3]) = (0xB0, 60);
                        for (o, v) in [(20, max), (24, descs), (28, gran), (32, align)] { d[o..o + 4].copy_from_slice(&v.to_be_bytes()); }
                        Some(d)
                    }
                    (0xB2, Some(_)) => Some(vec![0, 0xB2, 0, 4, 0, (self.lbpu as u8) << 7, 0, 0]),
                    _ => None,
                };
                match d { Some(mut d) => { d.truncate(dlen); Stage::DataIn(d) } None => self.check(5, 0x24, 0) }
            }
            0x42 => {
                assert_eq!((flags, cdb[1], dlen, u16::from_be_bytes([cdb[7], cdb[8]])), (0, 0, 24, 24));
                if self.unmap_reject { self.check(5, 0x20, 0) } else { Stage::Unmap }
            }
            0x12 => {
                let mut d = vec![0u8; 36];
                d[0] = self.dtype;
                d[1] = (self.rmb as u8) << 7;
                d[2] = self.ver;
                d[8..16].copy_from_slice(b"MOCK    ");
                d.truncate(dlen);
                Stage::DataIn(d)
            }
            0x25 => {
                let mut d = vec![0u8; 8];
                let last = if self.cap10_saturates { 0xFFFF_FFFF } else { (self.sectors - 1) as u32 };
                d[0..4].copy_from_slice(&last.to_be_bytes());
                d[4..8].copy_from_slice(&(self.ss as u32).to_be_bytes());
                Stage::DataIn(d)
            }
            0x9E => {
                assert_eq!(cdb[1], 0x10);
                let mut d = vec![0u8; 32];
                d[0..8].copy_from_slice(&(self.sectors - 1).to_be_bytes());
                d[8..12].copy_from_slice(&(self.ss as u32).to_be_bytes());
                d[14] = (self.lbpme as u8) << 7;
                d.truncate(dlen);
                Stage::DataIn(d)
            }
            0x1A => {
                let mut d = vec![0, 0, (if self.wp { 0x80 } else { 0 }) | (if self.dpofua { 0x10 } else { 0 }), 8];
                d.extend([0; 8]); // block descriptor
                d.extend([0x01, 10, 0xC4, 8, 0, 0, 0, 0, 0, 0, 0, 0]); // error recovery: bit 2 set is not WCE
                d.extend([0x5C, 0x01, 0, 2, 4, 4]); // with a subpage: long header
                if self.f.modes != Modes::NoCachePage {
                    d.extend([0x08, 18, if self.f.modes == Modes::WriteThrough { 0 } else { 0x04 }]);
                    d.extend([0; 17]);
                }
                d[0] = d.len() as u8 - 1;
                if self.f.modes == Modes::HeaderOnly { d.truncate(4); }
                d.truncate(dlen);
                if self.f.modes == Modes::Refused { self.check(5, 0x24, 0) } else { Stage::DataIn(d) }
            }
            0x28 | 0x88 => {
                assert_eq!(flags, 0x80);
                let (lba, n) = if op == 0x28 {
                    (lba10(), u16::from_be_bytes(cdb[7..9].try_into().unwrap()) as u64)
                } else {
                    (lba16(), u32::from_be_bytes(cdb[10..14].try_into().unwrap()) as u64)
                };
                assert_eq!(dlen as u64, n * self.ss as u64);
                self.max_rw_bytes = self.max_rw_bytes.max(dlen);
                if self.f.check_once {
                    self.f.check_once = false;
                    self.check(3, 0x11, 0)
                } else {
                    let mut d = Vec::new();
                    for i in 0..n {
                        d.extend(self.sector(lba + i));
                    }
                    Stage::DataIn(d)
                }
            }
            0x2A | 0x8A => {
                assert_eq!(flags, 0);
                let fua = cdb[1] & 0x08 != 0;
                let rej = fua && self.fua_reject;
                if !rej {
                    if fua { self.fua_writes += 1 } else { self.plain_writes += 1 }
                }
                let (lba, n) = if op == 0x2A {
                    (lba10(), u16::from_be_bytes(cdb[7..9].try_into().unwrap()) as u64)
                } else {
                    (lba16(), u32::from_be_bytes(cdb[10..14].try_into().unwrap()) as u64)
                };
                assert_eq!(dlen as u64, n * self.ss as u64);
                self.max_rw_bytes = self.max_rw_bytes.max(dlen);
                if rej {
                    self.check(5, self.fua_asc, 0)
                } else if self.f.check_once {
                    self.f.check_once = false;
                    self.check(3, 0x0C, 0)
                } else {
                    Stage::DataOut { need: dlen, lba }
                }
            }
            0x1B => match self.f.stop_key {
                Some(k) => self.check(k, 0x24, 0),
                None => {
                    self.stops.push(cdb[4]);
                    if cdb[4] & 2 != 0 && !self.f.keeps_medium { self.ejected = cdb[4] & 1 == 0; }
                    Stage::Csw { residue: 0, status: 0 }
                }
            },
            0x35 => match self.f.sync_key {
                Some(k) => self.check(k, self.f.sync_asc, 0),
                None => self.check(5, 0x20, 0), // not supported: ILLEGAL REQUEST
            },
            _ => self.check(5, 0x20, 0),
        };
        if dlen > 0 && matches!(self.stage, Stage::Csw { status: 1, .. }) {
            self.skip_data = Some(flags & 0x80 != 0);
        }
    }
}

impl BulkTransport for Mock {
    fn bulk_out(&mut self, data: &[u8], _t: u32) -> Result<usize, UsbErr> {
        match std::mem::replace(&mut self.stage, Stage::Idle) {
            Stage::Idle => {
                self.on_cbw(data);
                Ok(data.len())
            }
            Stage::DataOut { need, lba } => {
                assert_eq!(data.len(), need);
                if self.f.stall_data {
                    self.f.stall_data = false;
                    self.halted_out = true;
                    self.sense = [3, 0x0C, 0];
                    self.stage = Stage::Csw { residue: need as u32, status: 1 };
                    return Err(UsbErr::Stall);
                }
                for (i, c) in data.chunks(self.ss).enumerate() {
                    self.store.insert(lba + i as u64, c.to_vec());
                }
                self.stage = Stage::Csw { residue: 0, status: 0 };
                Ok(data.len())
            }
            Stage::Unmap => {
                assert_eq!((data.len(), &data[..8]), (24, &[0, 22, 0, 16, 0, 0, 0, 0][..]));
                self.unmaps.push((u64::from_be_bytes(data[8..16].try_into().unwrap()), u32::from_be_bytes(data[16..20].try_into().unwrap())));
                self.stage = Stage::Csw { residue: 0, status: 0 };
                Ok(24)
            }
            Stage::Csw { residue, status } if self.skip_data == Some(false) => {
                self.skip_data = None;
                self.halted_out = true;
                self.stage = Stage::Csw { residue, status };
                Err(UsbErr::Stall)
            }
            other => {
                self.stage = other;
                Err(UsbErr::Timeout)
            }
        }
    }

    fn bulk_in(&mut self, buf: &mut [u8], _t: u32) -> Result<usize, UsbErr> {
        match std::mem::replace(&mut self.stage, Stage::Idle) {
            Stage::DataIn(mut v) => {
                if self.halted_in {
                    self.stage = Stage::DataIn(v);
                    return Err(UsbErr::Stall);
                }
                if self.f.stall_data && v.len() > 64 {
                    self.f.stall_data = false;
                    self.halted_in = true;
                    self.sense = [3, 0x11, 0];
                    self.stage = Stage::Csw { residue: v.len() as u32, status: 1 };
                    return Err(UsbErr::Stall);
                }
                let mut residue = 0;
                if self.f.short_read && v.len() > 64 {
                    self.f.short_read = false;
                    let keep = v.len() / 2;
                    residue = (v.len() - keep) as u32;
                    v.truncate(keep);
                }
                let n = v.len().min(buf.len());
                buf[..n].copy_from_slice(&v[..n]);
                self.stage = Stage::Csw { residue, status: 0 };
                Ok(n)
            }
            Stage::Csw { residue, status } => {
                if self.skip_data == Some(true) {
                    self.skip_data = None;
                    self.halted_in = true;
                }
                if self.halted_in {
                    self.stage = Stage::Csw { residue, status };
                    return Err(UsbErr::Stall);
                }
                if self.f.stall_csw {
                    self.f.stall_csw = false;
                    self.halted_in = true;
                    self.stage = Stage::Csw { residue, status };
                    return Err(UsbErr::Stall);
                }
                let mut sig = CSW_SIG;
                let mut tag = self.tag;
                let mut status = status;
                if self.f.bad_sig {
                    self.f.bad_sig = false;
                    sig = 0xDEAD_BEEF;
                }
                if self.f.tag_mismatch {
                    self.f.tag_mismatch = false;
                    tag ^= 0x100;
                }
                if self.f.phase_error {
                    self.f.phase_error = false;
                    status = 2;
                }
                buf[0..4].copy_from_slice(&sig.to_le_bytes());
                buf[4..8].copy_from_slice(&tag.to_le_bytes());
                buf[8..12].copy_from_slice(&residue.to_le_bytes());
                buf[12] = status;
                Ok(13)
            }
            other => {
                self.stage = other;
                Err(UsbErr::Timeout)
            }
        }
    }

    fn class_control_out(&mut self, request: u8, value: u16, index: u16, data: &[u8]) -> Result<(), UsbErr> {
        assert_eq!((request, value, index, data.len()), (0xFF, 0, 5, 0));
        self.resets += 1;
        self.stage = Stage::Idle;
        Ok(())
    }

    fn class_control_in(&mut self, request: u8, _v: u16, index: u16, buf: &mut [u8]) -> Result<usize, UsbErr> {
        assert_eq!((request, index), (0xFE, 5));
        if self.f.max_lun_stall {
            return Err(UsbErr::Stall);
        }
        buf[0] = self.max_lun;
        Ok(1)
    }

    fn clear_halt_in(&mut self) -> Result<(), UsbErr> {
        self.clears_in += 1;
        self.halted_in = false;
        Ok(())
    }
    fn clear_halt_out(&mut self) -> Result<(), UsbErr> {
        self.clears_out += 1;
        self.halted_out = false;
        Ok(())
    }
    fn interface_number(&self) -> u8 {
        5
    }
}

fn no_delay(_ms: u32) {}

use std::cell::Cell;
thread_local! { static DELAYED: Cell<u32> = Cell::new(0); }
fn count_delay(ms: u32) {
    DELAYED.with(|d| d.set(d.get() + ms));
}
fn delayed() -> u32 {
    DELAYED.with(|d| d.get())
}

fn disk(m: Mock) -> ScsiDisk<Mock> {
    ScsiDisk::new(m, no_delay)
}

fn ready(m: Mock) -> ScsiDisk<Mock> {
    let mut d = disk(m);
    d.init().expect("init");
    d
}

fn expect(ss: usize, lba: u64, buf: &[u8]) {
    for (i, c) in buf.chunks(ss).enumerate() {
        assert_eq!(c, &Mock::pattern(lba + i as u64, ss)[..], "sector {}", lba + i as u64);
    }
}

#[test]
fn init_512_and_4096() {
    for ss in [512usize, 4096] {
        let d = ready(Mock::new(ss, 2048));
        assert_eq!(d.sector_size() as usize, ss);
        assert_eq!(d.capacity_sectors(), 2048);
        assert!(!d.read_only());
    }
}

#[test]
fn removable_is_the_inquiry_bit() {
    assert!(!ready(Mock::new(512, 64)).removable());
    let mut m = Mock::new(512, 64);
    m.rmb = true;
    assert!(ready(m).removable());
}

#[test]
fn reject_sector_size_2048() {
    let mut d = disk(Mock::new(2048, 100));
    assert_eq!(d.init(), Err(MscErr::UnsupportedSectorSize(2048)));
}

#[test]
fn cd_drive_is_a_read_only_disk_of_2048_byte_sectors() {
    let mut m = Mock::new(2048, 100);
    m.dtype = 5;
    let mut d = ready(m);
    assert_eq!((d.sector_size(), d.capacity_sectors(), d.read_only()), (2048, 100, true));
    let mut buf = vec![0u8; 2048 * 3];
    d.read_sectors(7, &mut buf).unwrap();
    expect(2048, 7, &buf);
    assert_eq!(d.write_sectors(7, &buf), Err(MscErr::WriteProtected));
    // A drive that claims another sector size is not taken.
    let mut m = Mock::new(512, 100);
    m.dtype = 5;
    assert_eq!(disk(m).init(), Err(MscErr::UnsupportedSectorSize(512)));
}

#[test]
fn roundtrip_512_and_4096() {
    for ss in [512usize, 4096] {
        let mut d = ready(Mock::new(ss, 1024));
        let mut buf = vec![0u8; ss * 4];
        d.read_sectors(10, &mut buf).unwrap();
        expect(ss, 10, &buf);
        let data: Vec<u8> = (0..ss * 3).map(|i| (i * 7 + 1) as u8).collect();
        d.write_sectors(100, &data).unwrap();
        let mut back = vec![0u8; ss * 3];
        d.read_sectors(100, &mut back).unwrap();
        assert_eq!(back, data);
        d.flush().unwrap(); // device answers ILLEGAL REQUEST: ignored
    }
}

#[test]
fn capacity16_when_cap10_saturates() {
    let sectors = 0x1_0000_0010u64;
    let mut m = Mock::new(512, sectors);
    m.cap10_saturates = true;
    let mut d = ready(m);
    assert_eq!(d.capacity_sectors(), sectors);
    assert!(d.transport_mut().cmds.contains(&0x9E));
}

#[test]
fn rw16_beyond_32bit_lba() {
    let sectors = 0x1_0000_1000u64;
    let mut m = Mock::new(512, sectors);
    m.cap10_saturates = true;
    let mut d = ready(m);
    let lba = 0xFFFF_FFF0u64; // lba + count crosses 2^32
    let mut buf = vec![0u8; 512 * 32];
    d.read_sectors(lba, &mut buf).unwrap();
    expect(512, lba, &buf);
    assert!(d.transport_mut().cmds.contains(&0x88));
    let w: Vec<u8> = vec![0xA5; 512 * 2];
    d.write_sectors(0x1_0000_0000, &w).unwrap();
    assert!(d.transport_mut().cmds.contains(&0x8A));
    let mut b2 = vec![0u8; 1024];
    d.read_sectors(0x1_0000_0000, &mut b2).unwrap();
    assert_eq!(b2, w);
}

#[test]
fn small_lba_uses_10_byte_cdbs() {
    let mut d = ready(Mock::new(512, 100));
    let mut b = vec![0u8; 512];
    d.read_sectors(1, &mut b).unwrap();
    assert!(d.transport_mut().cmds.contains(&0x28));
    assert!(!d.transport_mut().cmds.contains(&0x88));
}

#[test]
fn chunking_over_64k() {
    for ss in [512usize, 4096] {
        let sectors = 1024u64;
        let mut d = ready(Mock::new(ss, sectors));
        let n = 300 * 1024 / ss;
        let mut buf = vec![0u8; n * ss];
        d.read_sectors(3, &mut buf).unwrap();
        expect(ss, 3, &buf);
        assert_eq!(d.transport_mut().max_rw_bytes, crate::msc::scsi::MAX_CHUNK_BYTES);
        let reads = d.transport_mut().cmds.iter().filter(|&&c| c == 0x28).count();
        assert_eq!(reads, 3); // 300 KiB / 120 KiB
        let w: Vec<u8> = (0..n * ss).map(|i| (i ^ (i >> 8)) as u8).collect();
        d.write_sectors(5, &w).unwrap();
        let mut back = vec![0u8; n * ss];
        d.read_sectors(5, &mut back).unwrap();
        assert_eq!(back, w);
    }
}

#[test]
fn write_protect_detected() {
    let mut m = Mock::new(512, 64);
    m.wp = true;
    let mut d = ready(m);
    assert!(d.read_only());
    assert_eq!(d.write_sectors(0, &[0u8; 512]), Err(MscErr::WriteProtected));
    let mut b = [0u8; 512];
    d.read_sectors(0, &mut b).unwrap();
}

#[test]
fn bad_args_rejected() {
    let mut d = ready(Mock::new(512, 8));
    let mut b = [0u8; 100];
    assert_eq!(d.read_sectors(0, &mut b), Err(MscErr::InvalidArg));
    let mut b = [0u8; 1024];
    assert_eq!(d.read_sectors(7, &mut b), Err(MscErr::InvalidArg));
}

#[test]
fn fault_unit_attention_on_first_tur() {
    let mut m = Mock::new(512, 64);
    m.f.ua_turs = 1;
    m.f.not_ready_turs = 2;
    let mut d = ScsiDisk::new(m, count_delay);
    d.init().unwrap();
    assert!(delayed() >= 3 * 250);
    assert_eq!(d.capacity_sectors(), 64);
}

#[test]
fn fault_never_ready_gives_up_after_10s() {
    let mut m = Mock::new(512, 64);
    m.f.never_ready = true;
    let mut d = ScsiDisk::new(m, count_delay);
    assert!(d.init().is_err());
    let w = delayed();
    assert!((10_000..=11_000).contains(&w), "waited {w}");
}

#[test]
fn fault_data_phase_stall_in() {
    let mut d = ready(Mock::new(512, 64));
    d.transport_mut().f.stall_data = true;
    let mut b = vec![0u8; 512 * 2];
    d.read_sectors(4, &mut b).unwrap(); // recovered by retry
    expect(512, 4, &b);
    assert_eq!(d.transport_mut().clears_in, 1);
    assert_eq!(d.transport_mut().resets, 0);
}

#[test]
fn fault_data_phase_stall_out() {
    let mut d = ready(Mock::new(512, 64));
    d.transport_mut().f.stall_data = true;
    let w = vec![0x42u8; 512];
    d.write_sectors(9, &w).unwrap();
    assert_eq!(d.transport_mut().clears_out, 1);
    let mut b = vec![0u8; 512];
    d.read_sectors(9, &mut b).unwrap();
    assert_eq!(b, w);
}

#[test]
fn fault_csw_stall_retried_once_without_reset() {
    let mut d = ready(Mock::new(512, 64));
    d.transport_mut().f.stall_csw = true;
    let mut b = vec![0u8; 512];
    d.read_sectors(0, &mut b).unwrap();
    expect(512, 0, &b);
    assert_eq!(d.transport_mut().clears_in, 1);
    assert_eq!(d.transport_mut().resets, 0);
}

#[test]
fn fault_bad_csw_signature_triggers_reset_recovery() {
    let mut d = ready(Mock::new(512, 64));
    d.transport_mut().f.bad_sig = true;
    let mut b = vec![0u8; 512];
    d.read_sectors(2, &mut b).unwrap();
    expect(512, 2, &b);
    let m = d.transport_mut();
    assert_eq!(m.resets, 1);
    assert!(m.clears_in >= 1 && m.clears_out >= 1);
}

#[test]
fn fault_tag_mismatch_triggers_reset_recovery() {
    let mut d = ready(Mock::new(512, 64));
    d.transport_mut().f.tag_mismatch = true;
    let mut b = vec![0u8; 512];
    d.read_sectors(2, &mut b).unwrap();
    assert_eq!(d.transport_mut().resets, 1);
}

#[test]
fn fault_phase_error_triggers_reset_recovery() {
    let mut d = ready(Mock::new(512, 64));
    d.transport_mut().f.phase_error = true;
    let mut b = vec![0u8; 512];
    d.read_sectors(2, &mut b).unwrap();
    expect(512, 2, &b);
    assert_eq!(d.transport_mut().resets, 1);
}

#[test]
fn fault_short_read_with_residue_is_retried() {
    let mut d = ready(Mock::new(512, 64));
    d.transport_mut().f.short_read = true;
    let mut b = vec![0u8; 512 * 4];
    d.read_sectors(8, &mut b).unwrap();
    expect(512, 8, &b);
    let reads = d.transport_mut().cmds.iter().filter(|&&c| c == 0x28).count();
    assert_eq!(reads, 2);
}

#[test]
fn fault_check_condition_then_success() {
    let mut d = ready(Mock::new(512, 64));
    d.transport_mut().f.check_once = true;
    let mut b = vec![0u8; 512];
    d.read_sectors(1, &mut b).unwrap();
    expect(512, 1, &b);
    // READ, REQUEST SENSE, READ
    let cmds = &d.transport_mut().cmds;
    let tail: Vec<u8> = cmds[cmds.len() - 3..].to_vec();
    assert_eq!(tail, vec![0x28, 0x03, 0x28]);
}

#[test]
fn bot_level_phase_error_reports_and_recovers() {
    let mut m = Mock::new(512, 64);
    m.f.phase_error = true;
    let mut bot = Bot::new(m);
    let r = bot.execute(0, &[0u8; 6], Data::None);
    assert_eq!(r, Err(BotErr::Phase));
    assert_eq!(bot.transport.resets, 1);
    // Next command works and tags keep incrementing.
    assert!(bot.execute(0, &[0u8; 6], Data::None).is_ok());
}

#[test]
fn bot_level_residue_reported() {
    let mut m = Mock::new(512, 64);
    m.f.short_read = true;
    let mut bot = Bot::new(m);
    let mut cdb = [0u8; 10];
    cdb[0] = 0x28;
    cdb[8] = 4;
    let mut buf = vec![0u8; 2048];
    let c = bot.execute(0, &cdb, Data::In(&mut buf)).unwrap();
    assert_eq!(c.transferred, 1024);
    assert_eq!(c.residue, 1024);
}

#[test]
fn max_lun_stall_means_zero() {
    let mut m = Mock::new(512, 64);
    m.f.max_lun_stall = true;
    m.max_lun = 3;
    let mut bot = Bot::new(m);
    assert_eq!(bot.max_lun(), 0);
    bot.transport.f.max_lun_stall = false;
    assert_eq!(bot.max_lun(), 3);
}

#[test]
fn picks_first_ready_lun() {
    let mut m = Mock::new(512, 64);
    m.max_lun = 2;
    m.lun0_empty = true;
    let mut d = ready(m);
    assert_eq!(d.lun(), 1);
    let mut b = vec![0u8; 512];
    d.read_sectors(0, &mut b).unwrap();
}

#[test]
fn cbw_tags_increment() {
    struct Spy(Vec<u32>);
    impl BulkTransport for Spy {
        fn bulk_out(&mut self, d: &[u8], _: u32) -> Result<usize, UsbErr> {
            self.0.push(u32::from_le_bytes(d[4..8].try_into().unwrap()));
            Ok(d.len())
        }
        fn bulk_in(&mut self, b: &mut [u8], _: u32) -> Result<usize, UsbErr> {
            let tag = *self.0.last().unwrap();
            b[0..4].copy_from_slice(&CSW_SIG.to_le_bytes());
            b[4..8].copy_from_slice(&tag.to_le_bytes());
            b[8..13].fill(0);
            Ok(13)
        }
        fn class_control_out(&mut self, _: u8, _: u16, _: u16, _: &[u8]) -> Result<(), UsbErr> { Ok(()) }
        fn class_control_in(&mut self, _: u8, _: u16, _: u16, _: &mut [u8]) -> Result<usize, UsbErr> { Ok(0) }
        fn clear_halt_in(&mut self) -> Result<(), UsbErr> { Ok(()) }
        fn clear_halt_out(&mut self) -> Result<(), UsbErr> { Ok(()) }
        fn interface_number(&self) -> u8 { 0 }
    }
    let mut bot = Bot::new(Spy(vec![]));
    for _ in 0..3 {
        bot.execute(0, &[0u8; 6], Data::None).unwrap();
    }
    assert_eq!(bot.transport.0[2], bot.transport.0[0] + 2);
}

fn sync_cmds(d: &mut ScsiDisk<Mock>) -> usize { d.transport_mut().cmds.iter().filter(|&&c| c == 0x35).count() }

/// A stick that says it has no write cache, or does not say, gets no SYNCHRONIZE CACHE: it may take seconds
/// over one or fail it.
#[test]
fn flush_only_with_a_write_cache() {
    for (modes, cache) in [(Modes::WriteBack, true), (Modes::WriteThrough, false), (Modes::NoCachePage, false),
                           (Modes::HeaderOnly, false), (Modes::Refused, false)] {
        let mut m = Mock::new(512, 64);
        m.f.modes = modes;
        m.f.sync_key = Some(3); // MEDIUM ERROR, if it is sent
        m.dpofua = true;
        let mut d = ready(m);
        assert_eq!((d.write_cache(), d.supports_fua(), d.read_only()), (cache, cache, false));
        assert_eq!(d.flush().is_err(), cache);
        assert_eq!(sync_cmds(&mut d) != 0, cache);
        d.write_sectors_fua(3, &[7; 512], true).unwrap();
        assert_eq!((d.transport_mut().fua_writes, d.transport_mut().plain_writes), if cache { (1, 0) } else { (0, 1) });
    }
}

#[test]
fn write_protected_disk_has_nothing_to_flush() {
    let mut m = Mock::new(512, 64);
    m.wp = true;
    let mut d = ready(m);
    assert_eq!((d.read_only(), d.write_cache()), (true, false));
    d.flush().unwrap();
    assert_eq!(sync_cmds(&mut d), 0);
}

/// Devices that hide their cache, or choke on MODE SENSE.
#[test]
fn write_cache_quirks() {
    for (vid, pid, modes, asked, cache) in [
        (0x0480, 0xd010, Modes::WriteThrough, false, true), (0x0bc2, 0x2300, Modes::NoCachePage, true, true),
        (0x0bc2, 0x2300, Modes::WriteThrough, true, false), (0x0951, 0x1697, Modes::WriteBack, false, false),
        (0x1234, 0x5678, Modes::NoCachePage, true, false),
    ] {
        let mut m = Mock::new(512, 64);
        m.f.modes = modes;
        let mut d = ScsiDisk::new(m, |_| {});
        d.set_ids(vid, pid);
        d.init().unwrap();
        assert_eq!((d.transport_mut().cmds.contains(&0x1A), d.write_cache()), (asked, cache), "{vid:04x}:{pid:04x}");
    }
}

#[test]
fn refused_flush_is_not_sent_again() {
    let mut d = ready(Mock::new(512, 64));
    d.transport_mut().f.sync_key = Some(5); // ILLEGAL REQUEST
    for _ in 0..3 { d.flush().unwrap(); }
    assert!(d.sync_cache_unsupported());
    assert_eq!(sync_cmds(&mut d), 1);
}

#[test]
fn soft_error_does_not_stop_later_flushes() {
    for key in [0u8, 1] { // NO SENSE, RECOVERED ERROR
        let mut d = ready(Mock::new(512, 64));
        d.transport_mut().f.sync_key = Some(key);
        d.transport_mut().f.sync_asc = 0x17; // without a code NO SENSE is a failure, see below
        for n in 1..=3 {
            d.flush().unwrap();
            assert_eq!(sync_cmds(&mut d), n, "one command per flush, no retries (key {key})");
        }
        assert!(!d.sync_cache_unsupported(), "key {key}");
        d.transport_mut().f.sync_key = Some(3); // MEDIUM ERROR
        assert!(d.flush().is_err(), "a real error after a soft one is reported (key {key})");
    }
}

/// A flush that failed is only done when the device says so.
#[test]
fn flush_without_a_readable_reason_fails() {
    use SenseReply::*;
    for (reply, key) in [(Fixed, 0u8), (Descriptor, 0), (Refused, 1), (Short(0), 1), (Short(2), 1), (Padded(0), 1), (Padded(2), 1)] {
        let mut d = ready(Mock::new(512, 64));
        d.transport_mut().f.sync_key = Some(key);
        d.transport_mut().f.sense_reply = reply;
        assert!(d.flush().is_err());
        assert!(!d.sync_cache_unsupported());
        d.transport_mut().f.sense_reply = Fixed;
        d.transport_mut().f.sync_key = Some(1);
        d.flush().unwrap();
    }
}

/// The write cache goes first, then the medium; what the drive did is what the caller hears.
#[test]
fn eject_flushes_and_tells_whether_the_medium_left() {
    let mut d = ready(Mock::new(512, 100));
    let from = d.transport_mut().cmds.len();
    d.transport_mut().f.ua_turs = 1;
    assert_eq!(d.start_stop(2).unwrap(), true);
    let cmds: Vec<u8> = d.transport_mut().cmds[from..].iter().copied().filter(|&c| c != 0x03).collect();
    assert_eq!(cmds, [0x35, 0x1B, 0x00, 0x00]);
    assert_eq!(d.transport_mut().stops, [2]);

    let mut d = ready(Mock::new(512, 100));
    d.transport_mut().f.keeps_medium = true;
    assert_eq!(d.start_stop(2).unwrap(), false);
    assert_eq!(d.start_stop(0).unwrap(), false);
    assert_eq!(d.start_stop(1).unwrap(), false);
    assert_eq!(d.transport_mut().stops, [2, 0, 1]);
}

#[test]
fn eject_stops_nothing_when_the_flush_fails_and_reports_a_refusal() {
    let mut m = Mock::new(512, 100);
    m.f.sync_key = Some(3);
    let mut d = ready(m);
    assert!(d.start_stop(2).is_err());
    assert!(d.transport_mut().stops.is_empty() && !d.transport_mut().ejected);

    let mut m = Mock::new(512, 100);
    m.f.stop_key = Some(5);
    let mut d = ready(m);
    assert!(d.start_stop(2).is_err());
    assert_eq!(d.transport_mut().cmds.iter().filter(|&&c| c == 0x1B).count(), 1);
}

#[test]
fn descriptor_sense_is_understood() {
    let mut d = ready(Mock::new(512, 64));
    d.transport_mut().f.sense_reply = SenseReply::Descriptor;
    d.transport_mut().f.sync_key = Some(1); // RECOVERED ERROR
    d.flush().unwrap();
    d.transport_mut().f.sync_key = Some(3); // MEDIUM ERROR
    assert_eq!(d.flush(), Err(MscErr::CheckCondition { key: 3, asc: 0, ascq: 0 }));
    d.transport_mut().f.sync_key = Some(5); // ILLEGAL REQUEST
    d.flush().unwrap();
    assert!(d.sync_cache_unsupported());
}

#[test]
fn refused_sync_cache_means_write_through() {
    let mut d = ready(Mock::new(512, 64));
    assert!(d.has_volatile_cache(), "a cache is assumed until the device refuses the command");
    d.flush().unwrap(); // the mock answers ILLEGAL REQUEST
    assert!(!d.has_volatile_cache());
}

#[test]
fn failed_sync_cache_keeps_the_cache_volatile() {
    let mut d = ready(Mock::new(512, 64));
    d.transport_mut().f.sync_key = Some(3); // MEDIUM ERROR
    assert!(d.flush().is_err());
    assert!(d.has_volatile_cache(), "a failed flush must not turn into a write-through device");
}

#[test]
fn flush_real_error_still_fails() {
    let mut d = ready(Mock::new(512, 64));
    d.transport_mut().f.sync_key = Some(3); // MEDIUM ERROR
    assert!(d.flush().is_err());
    assert!(!d.sync_cache_unsupported());
}

// ── ladder budget: atomic callers (lane usbladder) ──────────────────────────
// A dead stick: every bulk transfer runs into its 5 s deadline. The clock is
// per thread and advances 5 s per bulk transfer, so other tests (which see a
// clock that never moves) are unaffected.
thread_local! { static FAKE_NOW: Cell<u64> = Cell::new(0); }
fn fake_now() -> u64 { FAKE_NOW.with(|c| c.get()) }
fn fake_relax() {}
fn fake_log(_: &str) {}

struct Dead { cbws: u32 }
impl BulkTransport for Dead {
    fn bulk_out(&mut self, _: &[u8], _: u32) -> Result<usize, UsbErr> {
        self.cbws += 1;
        FAKE_NOW.with(|c| c.set(c.get() + 5_000_000_000));
        Err(UsbErr::Timeout)
    }
    fn bulk_in(&mut self, _: &mut [u8], _: u32) -> Result<usize, UsbErr> {
        FAKE_NOW.with(|c| c.set(c.get() + 5_000_000_000));
        Err(UsbErr::Timeout)
    }
    fn class_control_out(&mut self, _: u8, _: u16, _: u16, _: &[u8]) -> Result<(), UsbErr> { Ok(()) }
    fn class_control_in(&mut self, _: u8, _: u16, _: u16, _: &mut [u8]) -> Result<usize, UsbErr> { Ok(0) }
    fn clear_halt_in(&mut self) -> Result<(), UsbErr> { Ok(()) }
    fn clear_halt_out(&mut self) -> Result<(), UsbErr> { Ok(()) }
    fn interface_number(&self) -> u8 { 0 }
}

fn dead_ladder(atomic: bool) -> (u32, u64) {
    crate::platform::install(crate::platform::Hooks { now_ns: fake_now, relax: fake_relax, log: fake_log });
    FAKE_NOW.with(|c| c.set(0));
    let mut d = ScsiDisk::new(Dead { cbws: 0 }, no_delay);
    if atomic { d.set_atomic_probe(|| true); }
    assert!(d.flush().is_err());
    (d.transport_mut().cbws, fake_now() / 1_000_000_000)
}

#[test]
fn dead_stick_atomic_caller_gives_up_after_one_attempt() {
    let (cbws, s) = dead_ladder(true);
    assert_eq!(cbws, 1, "an atomic caller spins its CPU for the whole ladder ({s} s)");
    assert!(s <= 5, "{s} s");
    let (cbws, s) = dead_ladder(false);
    assert!(cbws >= 3 && s <= 35, "sleepable caller: {cbws} attempts, {s} s");
}

#[test]
fn fua_bit_set_when_dpofua() {
    let mut m = Mock::new(512, 64);
    m.dpofua = true;
    let mut d = ready(m);
    assert!(d.supports_fua());
    d.write_sectors_fua(3, &[7u8; 512], true).unwrap();
    d.write_sectors_fua(4, &[8u8; 512], false).unwrap();
    let m = d.transport_mut();
    assert_eq!((m.fua_writes, m.plain_writes), (1, 1));
}

#[test]
fn fua_not_used_without_dpofua() {
    let mut d = ready(Mock::new(512, 64));
    assert!(!d.supports_fua());
    d.write_sectors_fua(3, &[7u8; 512], true).unwrap();
    let m = d.transport_mut();
    assert_eq!((m.fua_writes, m.plain_writes), (0, 1));
}

#[test]
fn fua_refused_falls_back_to_plain_write() {
    let mut m = Mock::new(512, 64);
    m.dpofua = true;
    m.fua_reject = true;
    let mut d = ready(m);
    d.write_sectors_fua(3, &[7u8; 512], true).unwrap();
    assert!(!d.supports_fua());
    d.write_sectors_fua(4, &[7u8; 512], true).unwrap();
    let m = d.transport_mut();
    assert_eq!((m.fua_writes, m.plain_writes), (0, 2));
}

#[test]
fn quirk_device_gets_no_fua_bit_and_flush_is_used() {
    for (v, p) in [(0x152d, 0x0567), (0x152d, 0x0578), (0x152d, 0x2566), (0x152d, 0x2567), (0x357d, 0x7788)] {
        assert!(broken_fua(v, p));
    }
    assert!(broken_fua(0x152d, 0x0578) && !broken_fua(0x0781, 0x5581));
    let mut m = Mock::new(512, 64);
    m.dpofua = true;
    let mut d = ScsiDisk::new(m, no_delay);
    d.set_no_fua(true);
    d.init().unwrap();
    assert!(!d.supports_fua());
    d.write_sectors_fua(3, &[7u8; 512], true).unwrap();
    d.flush().unwrap();
    let m = d.transport_mut();
    assert_eq!((m.fua_writes, m.plain_writes), (0, 1));
    assert!(m.cmds.contains(&0x35));
}

#[test]
fn fua_on_write16_beyond_32bit_lba() {
    let mut m = Mock::new(512, 0x1_0000_0100);
    m.dpofua = true;
    m.cap10_saturates = true;
    let mut d = ready(m);
    d.write_sectors_fua(0x1_0000_0010, &[1u8; 512], true).unwrap();
    let m = d.transport_mut();
    assert!(m.cmds.contains(&0x8A));
    assert_eq!((m.fua_writes, m.plain_writes), (1, 0));
}

#[test]
fn fua_other_illegal_request_is_not_a_fua_refusal() {
    let mut m = Mock::new(512, 64);
    m.dpofua = true;
    m.fua_reject = true;
    m.fua_asc = 0x21; // LBA out of range style error, not "invalid field in CDB"
    let mut d = ready(m);
    assert!(d.write_sectors_fua(3, &[7u8; 512], true).is_err() || !d.supports_fua());
}

// ---- UNMAP ----------------------------------------------------------------

fn thin() -> Mock {
    let mut m = Mock::new(512, 100_000);
    (m.ver, m.lbpme, m.lbpu, m.b0) = (5, true, true, Some((4096, 1, 8, 0x8000_0003)));
    m
}

fn probed(m: Mock) -> ScsiDisk<Mock> {
    let mut d = disk(m);
    d.set_want_unmap(true);
    d.init().unwrap();
    d
}

#[test]
fn unmap_only_when_asked_for_and_announced() {
    // Not asked for: no optional command reaches the device.
    let mut d = ready(thin());
    assert_eq!(d.unmap(), None);
    let c = &d.transport_mut().cmds;
    assert_eq!((c.contains(&0x9E), c.iter().filter(|&&x| x == 0x12).count()), (false, 1));
    assert_eq!(d.unmap_blocks(8, 8), Ok(false));

    let u = probed(thin()).unmap().unwrap();
    assert_eq!((u.max, u.granularity, u.alignment), (4096, 8, 3));

    let change: [fn(&mut Mock); 8] = [
        |m| m.ver = 4, |m| m.lbpme = false, |m| m.lbpu = false, |m| m.b0 = None, |m| m.wp = true,
        |m| m.b0 = Some((0, 1, 8, 0)), |m| m.b0 = Some((4096, 0, 8, 0)), |m| m.b0 = Some((4, 1, 8, 0)),
    ];
    for (i, f) in change.into_iter().enumerate() {
        let mut m = thin();
        f(&mut m);
        let mut d = probed(m);
        assert_eq!(d.unmap(), None, "case {i}");
        // The disk works all the same.
        let mut b = [0u8; 512];
        d.read_sectors(9, &mut b).unwrap();
        expect(512, 9, &b);
    }
}

#[test]
fn unmap_command_names_exactly_the_range() {
    let mut d = probed(thin());
    assert_eq!(d.unmap_blocks(11, 16), Ok(true));
    assert_eq!(d.transport_mut().unmaps, vec![(11, 16)]);
    for (lba, n) in [(0, 0), (0, 4097), (99_999, 2), (u64::MAX, 1)] {
        assert_eq!(d.unmap_blocks(lba, n), Err(MscErr::InvalidArg));
    }
    assert_eq!(d.transport_mut().unmaps.len(), 1);
}

#[test]
fn unmap_refused_once_is_never_sent_again() {
    let mut m = thin();
    m.unmap_reject = true;
    let mut d = probed(m);
    assert_eq!(d.unmap_blocks(11, 8), Ok(false));
    assert_eq!(d.unmap(), None);
    assert_eq!(d.unmap_blocks(11, 8), Ok(false));
    assert_eq!(d.transport_mut().cmds.iter().filter(|&&c| c == 0x42).count(), 1);
}

#[test]
fn unmap_limits_from_short_or_wrong_pages() {
    use crate::msc::scsi::unmap_limits;
    let mut cap = [0u8; 32];
    cap[14] = 0x80;
    let mut b0 = [0u8; 64];
    (b0[1], b0[3], b0[23], b0[27]) = (0xB0, 60, 100, 1);
    let b2 = [0, 0xB2, 0, 4, 0, 0x80, 0, 0];
    // No granularity reported: single blocks.
    assert_eq!(unmap_limits(&cap, &b0, &b2).map(|u| (u.max, u.granularity, u.alignment)), Some((100, 1, 0)));
    assert_eq!(unmap_limits(&cap[..14], &b0, &b2), None);
    assert_eq!(unmap_limits(&cap, &b0[..35], &b2), None);
    assert_eq!(unmap_limits(&cap, &b0, &b2[..5]), None);
    assert_eq!(unmap_limits(&cap, &b2, &b0), None);
    // Older page B0 (12 bytes) in a longer buffer.
    b0[3] = 12;
    assert_eq!(unmap_limits(&cap, &b0, &b2), None);
}
