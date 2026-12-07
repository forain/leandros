//! MediaTek Bluetooth over USB: the MT7921K's BT half (0e8d:0608; MT7961 =
//! device id 0x7961). Written from the wire behaviour observed on the desktop's
//! own controller (docs/design/btmtk-wmt-sequence.md), not from any driver
//! source. The patch file is MediaTek's `BT_RAM_CODE_MT7961_1[a]_<n>_hdr.bin`
//! from linux-firmware (redistributable, staged by ports/alpine/firmware.list).
//!
//! 1. Three vendor register reads on EP0 (bmRequestType 0xC0, bRequest 0x63,
//!    wValue = reg >> 16, wIndex = reg & 0xffff, 4 bytes LE): 0x70010200 = chip
//!    id (0x7961), 0x80021004 = ROM/firmware version (low byte + 1 picks the
//!    patch), 0x70010020 = flavour (bit 7 set = the `1a` patch).
//! 2. The patch file: a 16-byte build-time string, a header, a section count at
//!    0x2c and 64-byte section maps from 0x60. Every map whose type (low 16
//!    bits) is 2 is a binary section (offset, size at +4/+8).
//! 3. WMT: an HCI command 0xfc6f whose parameters are `dir=1, op, dlen(le16 =
//!    payload + 1), flag, payload`. The answer is NOT on the interrupt
//!    endpoint: the host reads it with a vendor control IN (bmRequestType 0xC0,
//!    bRequest 1, wValue 0x30, 64 bytes) and gets an HCI vendor event
//!    `e4 plen 02 op dlen(le16) status`. For every binary section: WMT op 1
//!    (patch download) flag 0 with bytes 11..64 of the section map; status 2 in
//!    the answer = this section is already in the chip (a host-side restart or
//!    a kexec keeps it), 0 = send the section's bytes in <= 250-byte WMT op 1
//!    commands (flag 1 first, 3 last, 2 between), each answered.
//! 4. 100 ms settle, WMT op 6 (function control) flag 0, payload `01` (BT on),
//!    answered by status 0; then HCI vendor 0xfd98 `08 01`, as the Linux host
//!    does (Command Complete on the interrupt endpoint). From here it is a
//!    standard HCI controller (btd sends Reset next).
//!
//! Pure: the transport is the [`Link`] trait, so the whole sequence is
//! host-tested against a scripted controller (drivers/bt-tests).
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

pub const REG_CHIP_ID: u32 = 0x7001_0200;
pub const REG_FW_VERSION: u32 = 0x8002_1004;
pub const REG_FLAVOUR: u32 = 0x7001_0020;
pub const OP_WMT: u16 = 0xfc6f;
pub const OP_SETUP_CFG: u16 = 0xfd98;
pub const WMT_PATCH_DWNLD: u8 = 1;
pub const WMT_FUNC_CTRL: u8 = 6;
pub const CHIP_MT7961: u32 = 0x7961;
pub const PATCH_UNDONE: u8 = 0;
pub const PATCH_PROGRESS: u8 = 1;
pub const PATCH_DONE: u8 = 2;
pub const CHUNK: usize = 250;
const MAP_BASE: usize = 0x60;
const MAP_SIZE: usize = 64;
const SECTION_COUNT_AT: usize = 0x2c;
const MAP_SEND_FROM: usize = 11;

pub trait Link {
    /// Vendor register read (see the module docs); `None` = the transfer failed.
    fn reg_read(&mut self, reg: u32) -> Option<u32>;
    /// Sends one HCI command (`op_lo op_hi plen params…`, no H4 type) on EP0.
    fn send_cmd(&mut self, pkt: &[u8]) -> bool;
    /// The pending WMT answer (vendor control IN, up to 64 bytes); empty = none yet.
    fn wmt_recv(&mut self) -> Option<Vec<u8>>;
    /// Next HCI event from the interrupt endpoint (`evt plen params…`).
    fn event(&mut self, timeout_ms: u32) -> Option<Vec<u8>>;
    fn now_ms(&mut self) -> u64;
    fn sleep_ms(&mut self, ms: u32);
    fn log(&mut self, _msg: &str) {}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Read(u32),
    Send(u16),
    Timeout(&'static str),
    Status(&'static str, u8),
    Unsupported(String),
    Firmware(String),
}

impl Error {
    pub fn describe(&self) -> String {
        match self {
            Error::Read(r) => format!("register {:#010x} read failed", r),
            Error::Send(op) => format!("command {:#06x} not sent", op),
            Error::Timeout(what) => format!("{} timed out", what),
            Error::Status(what, s) => format!("{} failed, status {:#04x}", what, s),
            Error::Unsupported(m) | Error::Firmware(m) => m.clone(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub chip: u32,
    pub fw_version: u32,
    pub fw: String,
    pub sections: usize,
    pub already_done: usize,
    pub downloaded_bytes: usize,
    pub chunks: usize,
}

/// `BT_RAM_CODE_MT<chip>_1[a]_<ver+1>_hdr.bin`.
pub fn fw_name(chip: u32, fw_version: u32, flavour: u32) -> String {
    format!("BT_RAM_CODE_MT{:04x}_1{}_{:x}_hdr.bin", chip & 0xffff,
            if flavour & 0x80 != 0 { "a" } else { "" }, (fw_version & 0xff) + 1)
}

/// One binary section of a patch file: (map bytes to send, data offset, data size).
pub struct Section<'a> { pub map: &'a [u8], pub offset: usize, pub size: usize }

pub fn sections(fw: &[u8]) -> Result<Vec<Section<'_>>, String> {
    if fw.len() < MAP_BASE { return Err(format!("patch too short ({} bytes)", fw.len())); }
    let n = u32::from_le_bytes([fw[SECTION_COUNT_AT], fw[SECTION_COUNT_AT + 1], fw[SECTION_COUNT_AT + 2], fw[SECTION_COUNT_AT + 3]]) as usize;
    if n == 0 || n > 16 || MAP_BASE + n * MAP_SIZE > fw.len() { return Err(format!("bad section count {}", n)); }
    let mut v = Vec::new();
    for i in 0..n {
        let m = &fw[MAP_BASE + i * MAP_SIZE..MAP_BASE + (i + 1) * MAP_SIZE];
        let w = |o: usize| u32::from_le_bytes([m[o], m[o + 1], m[o + 2], m[o + 3]]) as usize;
        if w(0) & 0xffff != 2 { continue; }
        let (offset, size) = (w(4), w(8));
        if offset.checked_add(size).map_or(true, |e| e > fw.len()) {
            return Err(format!("section {} ({:#x}+{:#x}) past the end of the patch", i, offset, size));
        }
        v.push(Section { map: &m[MAP_SEND_FROM..], offset, size });
    }
    if v.is_empty() { return Err(String::from("no binary section in the patch")); }
    Ok(v)
}

/// The 0xfc6f command carrying a WMT request.
pub fn wmt_cmd(op: u8, flag: u8, payload: &[u8]) -> Vec<u8> {
    let dlen = payload.len() + 1;
    let mut p = Vec::with_capacity(8 + payload.len());
    p.extend_from_slice(&OP_WMT.to_le_bytes());
    p.push((5 + payload.len()) as u8);
    p.extend_from_slice(&[1, op, dlen as u8, (dlen >> 8) as u8, flag]);
    p.extend_from_slice(payload);
    p
}

/// A WMT answer (`e4 plen 02 op dlen(le16) status…`): (op, status).
pub fn parse_wmt_event(e: &[u8]) -> Option<(u8, u8)> {
    if e.len() < 7 || e[0] != 0xe4 || e[2] != 2 { return None; }
    Some((e[3], e[6]))
}

struct Ctx<'a, L: Link> { l: &'a mut L }

impl<L: Link> Ctx<'_, L> {
    fn wmt(&mut self, what: &'static str, op: u8, flag: u8, payload: &[u8]) -> Result<u8, Error> {
        if !self.l.send_cmd(&wmt_cmd(op, flag, payload)) { return Err(Error::Send(OP_WMT)); }
        let end = self.l.now_ms() + 2000;
        loop {
            if let Some(e) = self.l.wmt_recv() {
                if let Some((o, s)) = parse_wmt_event(&e) {
                    if o == op { return Ok(s); }
                }
            }
            if self.l.now_ms() >= end { return Err(Error::Timeout(what)); }
            self.l.sleep_ms(2);
        }
    }

    fn read(&mut self, reg: u32) -> Result<u32, Error> { self.l.reg_read(reg).ok_or(Error::Read(reg)) }

    fn patch(&mut self, fw: &[u8], rep: &mut Report) -> Result<(), Error> {
        let secs = sections(fw).map_err(Error::Firmware)?;
        rep.sections = secs.len();
        for (i, s) in secs.iter().enumerate() {
            let mut st = self.wmt("patch section map", WMT_PATCH_DWNLD, 0, s.map)?;
            for _ in 0..20 {
                if st != PATCH_PROGRESS { break; }
                self.l.sleep_ms(100);
                st = self.wmt("patch section map", WMT_PATCH_DWNLD, 0, s.map)?;
            }
            match st {
                PATCH_DONE => { rep.already_done += 1; continue; }
                PATCH_UNDONE => {}
                other => return Err(Error::Status("patch section map", other)),
            }
            self.l.log(&format!("section {}: downloading {} bytes", i, s.size));
            let data = &fw[s.offset..s.offset + s.size];
            let n = data.len().div_ceil(CHUNK);
            for (k, c) in data.chunks(CHUNK).enumerate() {
                let flag = if k == 0 { 1 } else if k + 1 == n { 3 } else { 2 };
                self.wmt("patch data", WMT_PATCH_DWNLD, flag, c)?;
                rep.chunks += 1;
            }
            rep.downloaded_bytes += data.len();
        }
        Ok(())
    }
}

/// Runs the whole set-up. `load(name)` returns `mediatek/<name>`.
pub fn setup<L: Link>(l: &mut L, load: &mut dyn FnMut(&str) -> Option<Vec<u8>>) -> Result<Report, Error> {
    let mut c = Ctx { l };
    let mut rep = Report::default();
    let chip = c.read(REG_CHIP_ID)? & 0xffff;
    let ver = c.read(REG_FW_VERSION)?;
    let flav = c.read(REG_FLAVOUR)?;
    rep.chip = chip;
    rep.fw_version = ver;
    c.l.log(&format!("chip {:#06x} rom/fw version {:#06x} flavour {:#04x}", chip, ver, flav));
    if chip != CHIP_MT7961 {
        return Err(Error::Unsupported(format!("unsupported MediaTek BT chip {:#06x}", chip)));
    }
    let name = fw_name(chip, ver, flav);
    let fw = load(&name).ok_or_else(|| Error::Firmware(format!("firmware mediatek/{} missing", name)))?;
    rep.fw = name;
    c.patch(&fw, &mut rep)?;
    c.l.sleep_ms(100);
    let st = c.wmt("function control", WMT_FUNC_CTRL, 0, &[0x01])?;
    if st != 0 { return Err(Error::Status("function control", st)); }
    // Observed right after function control on the working host; purpose not documented.
    let mut p = Vec::new();
    p.extend_from_slice(&OP_SETUP_CFG.to_le_bytes());
    p.extend_from_slice(&[2, 0x08, 0x01]);
    if !c.l.send_cmd(&p) { return Err(Error::Send(OP_SETUP_CFG)); }
    match c.l.event(1000) {
        Some(e) if e.first() == Some(&0x0e) && e.get(5).copied().unwrap_or(0) == 0 => {}
        Some(e) => c.l.log(&format!("setup cfg answer {:02x?}", &e[..e.len().min(8)])),
        None => c.l.log("setup cfg: no answer"),
    }
    Ok(rep)
}
