//! SMBIOS / DMI identity strings for `/sys/class/dmi/id/*`.
//!
//! The bootloader hands over the SMBIOS entry point (Limine `SmbiosRequest`). [`init`] reads the
//! structure table once, early, and keeps only the handful of strings sysfs shows (types 0-3, like
//! Linux's `dmi_save_ident`), so no table pointer outlives boot. [`parse`] is the pure part, tested on
//! the host (`boot/bootparse-tests`).
//!
//! Formatting follows Linux (`drivers/firmware/dmi_scan.c`, `dmi-id.c`): strings are the first of each
//! type, an attribute exists only when the structure is long enough to carry it, and the UUID is
//! rendered mixed-endian for SMBIOS >= 2.6.

use core::sync::atomic::{AtomicBool, Ordering};

/// Longest string kept per field (longer ones are cut).
pub const MAXS: usize = 96;

pub const BIOS_VENDOR: usize = 0;
pub const BIOS_VERSION: usize = 1;
pub const BIOS_DATE: usize = 2;
pub const SYS_VENDOR: usize = 3;
pub const PRODUCT_NAME: usize = 4;
pub const PRODUCT_VERSION: usize = 5;
pub const PRODUCT_SERIAL: usize = 6;
pub const PRODUCT_SKU: usize = 7;
pub const PRODUCT_FAMILY: usize = 8;
pub const BOARD_VENDOR: usize = 9;
pub const BOARD_NAME: usize = 10;
pub const BOARD_VERSION: usize = 11;
pub const BOARD_SERIAL: usize = 12;
pub const BOARD_ASSET_TAG: usize = 13;
pub const CHASSIS_VENDOR: usize = 14;
pub const CHASSIS_VERSION: usize = 15;
pub const CHASSIS_SERIAL: usize = 16;
pub const CHASSIS_ASSET_TAG: usize = 17;
pub const NFIELDS: usize = 18;

#[derive(Clone, Copy)]
pub struct Dmi {
    /// SMBIOS version, `major << 8 | minor`.
    pub ver: u16,
    len: [u8; NFIELDS],
    have: [bool; NFIELDS],
    s: [[u8; MAXS]; NFIELDS],
    pub uuid: Option<[u8; 16]>,
    pub chassis_type: Option<u8>,
    /// BIOS release and embedded-controller firmware release (major, minor), when reported.
    pub bios_rel: Option<(u8, u8)>,
    pub ec_rel: Option<(u8, u8)>,
}

impl Dmi {
    pub const EMPTY: Dmi = Dmi { ver: 0, len: [0; NFIELDS], have: [false; NFIELDS], s: [[0; MAXS]; NFIELDS],
        uuid: None, chassis_type: None, bios_rel: None, ec_rel: None };

    /// The trimmed string of field `f`, or `None` when the table does not carry it.
    pub fn field(&self, f: usize) -> Option<&[u8]> {
        if f < NFIELDS && self.have[f] { Some(&self.s[f][..self.len[f] as usize]) } else { None }
    }

    fn set(&mut self, f: usize, v: &[u8]) {
        if self.have[f] { return; } // first structure of a type wins
        let v = trim(v);
        let n = v.len().min(MAXS);
        self.s[f][..n].copy_from_slice(&v[..n]);
        self.len[f] = n as u8;
        self.have[f] = true;
    }

    /// The product UUID as Linux prints it in sysfs (36 characters, upper case).
    pub fn uuid_text(&self, out: &mut [u8; 36]) -> bool {
        let Some(u) = self.uuid else { return false };
        let mut b = u;
        if self.ver >= 0x0206 {
            b[0..4].reverse();
            b[4..6].reverse();
            b[6..8].reverse();
        }
        let mut o = 0;
        for (i, x) in b.iter().enumerate() {
            if matches!(i, 4 | 6 | 8 | 10) { out[o] = b'-'; o += 1; }
            out[o] = HEX[(x >> 4) as usize];
            out[o + 1] = HEX[(x & 15) as usize];
            o += 2;
        }
        true
    }
}

const HEX: &[u8; 16] = b"0123456789ABCDEF";

fn trim(mut v: &[u8]) -> &[u8] {
    while let [f, r @ ..] = v { if f.is_ascii_whitespace() { v = r } else { break } }
    while let [r @ .., l] = v { if l.is_ascii_whitespace() { v = r } else { break } }
    v
}

/// String `idx` (1-based) of a structure's string set; a missing string is empty.
fn string(strs: &[u8], idx: u8) -> &[u8] {
    strs.split(|&c| c == 0).nth(idx.wrapping_sub(1) as usize).unwrap_or(&[])
}

/// Parse a structure table. `ver` is `major << 8 | minor` of the entry point.
pub fn parse(ver: u16, table: &[u8]) -> Dmi {
    let mut d = Dmi::EMPTY;
    d.ver = ver;
    let mut off = 0usize;
    while off + 4 <= table.len() {
        let (ty, flen) = (table[off], table[off + 1] as usize);
        if ty == 127 || flen < 4 || off + flen > table.len() { break; }
        let f = &table[off..off + flen];
        // String set: up to the double NUL.
        let rest = &table[off + flen..];
        let mut end = 0usize;
        while end + 1 < rest.len() && !(rest[end] == 0 && rest[end + 1] == 0) { end += 1; }
        let strs = &rest[..end.min(rest.len())];
        let ident = |d: &mut Dmi, slot: usize, o: usize| {
            if flen > o { d.set(slot, if f[o] == 0 { &[] } else { string(strs, f[o]) }); }
        };
        match ty {
            0 => {
                ident(&mut d, BIOS_VENDOR, 4);
                ident(&mut d, BIOS_VERSION, 5);
                ident(&mut d, BIOS_DATE, 8);
                if flen >= 0x18 {
                    if f[0x14] != 0xFF { d.bios_rel.get_or_insert((f[0x14], f[0x15])); }
                    if f[0x16] != 0xFF { d.ec_rel.get_or_insert((f[0x16], f[0x17])); }
                }
            }
            1 => {
                ident(&mut d, SYS_VENDOR, 4);
                ident(&mut d, PRODUCT_NAME, 5);
                ident(&mut d, PRODUCT_VERSION, 6);
                ident(&mut d, PRODUCT_SERIAL, 7);
                if flen >= 0x19 && d.uuid.is_none() {
                    let mut u = [0u8; 16];
                    u.copy_from_slice(&f[8..24]);
                    if u != [0; 16] && u != [0xFF; 16] { d.uuid = Some(u); }
                }
                if flen >= 0x1b {
                    ident(&mut d, PRODUCT_SKU, 25);
                    ident(&mut d, PRODUCT_FAMILY, 26);
                }
            }
            2 => {
                ident(&mut d, BOARD_VENDOR, 4);
                ident(&mut d, BOARD_NAME, 5);
                ident(&mut d, BOARD_VERSION, 6);
                ident(&mut d, BOARD_SERIAL, 7);
                ident(&mut d, BOARD_ASSET_TAG, 8);
            }
            3 => {
                ident(&mut d, CHASSIS_VENDOR, 4);
                if d.chassis_type.is_none() && flen > 5 { d.chassis_type = Some(f[5] & 0x7F); }
                ident(&mut d, CHASSIS_VERSION, 6);
                ident(&mut d, CHASSIS_SERIAL, 7);
                ident(&mut d, CHASSIS_ASSET_TAG, 8);
            }
            _ => {}
        }
        off += flen + end + 2;
    }
    d
}

/// Locate the structure table from an SMBIOS entry point (`_SM3_` 64-bit or `_SM_` 32-bit).
/// Returns `(version, table physical address, table length)`.
pub fn entry(ep: &[u8]) -> Option<(u16, u64, usize)> {
    let sum = |b: &[u8]| b.iter().fold(0u8, |a, x| a.wrapping_add(*x));
    if ep.len() >= 24 && &ep[..5] == b"_SM3_" {
        let l = ep[6] as usize;
        if l < 24 || l > ep.len() || sum(&ep[..l]) != 0 { return None; }
        let ver = (ep[7] as u16) << 8 | ep[8] as u16;
        let len = u32::from_le_bytes(ep[12..16].try_into().ok()?) as usize;
        let addr = u64::from_le_bytes(ep[16..24].try_into().ok()?);
        return Some((ver, addr, len));
    }
    if ep.len() >= 31 && &ep[..4] == b"_SM_" && &ep[16..21] == b"_DMI_" {
        let l = ep[5] as usize;
        if l < 31 || l > ep.len() || sum(&ep[..l]) != 0 || sum(&ep[16..31]) != 0 { return None; }
        let ver = (ep[6] as u16) << 8 | ep[7] as u16;
        let len = u16::from_le_bytes(ep[22..24].try_into().ok()?) as usize;
        let addr = u32::from_le_bytes(ep[24..28].try_into().ok()?) as u64;
        return Some((ver, addr, len));
    }
    None
}

/// Upper bound of [`Dmi::encode`] output.
pub const BLOB_MAX: usize = 3 + 16 + 1 + 4 + NFIELDS * (1 + MAXS);

impl Dmi {
    /// Compact form carried across kexec (private multiboot2 tag / FDT property):
    /// `ver u16le, flags u8 (1 uuid, 2 chassis, 4 bios_rel, 8 ec_rel)`, the flagged values in that order,
    /// then per field a length byte (0xFF = absent) and the bytes. Returns the length written.
    pub fn encode(&self, out: &mut [u8; BLOB_MAX]) -> usize {
        out[..2].copy_from_slice(&self.ver.to_le_bytes());
        let mut fl = 0u8;
        let mut o = 3;
        if let Some(u) = self.uuid { fl |= 1; out[o..o + 16].copy_from_slice(&u); o += 16; }
        if let Some(c) = self.chassis_type { fl |= 2; out[o] = c; o += 1; }
        if let Some((a, b)) = self.bios_rel { fl |= 4; out[o] = a; out[o + 1] = b; o += 2; }
        if let Some((a, b)) = self.ec_rel { fl |= 8; out[o] = a; out[o + 1] = b; o += 2; }
        out[2] = fl;
        for f in 0..NFIELDS {
            match self.field(f) {
                Some(v) => { out[o] = v.len() as u8; out[o + 1..o + 1 + v.len()].copy_from_slice(v); o += 1 + v.len(); }
                None => { out[o] = 0xFF; o += 1; }
            }
        }
        o
    }

    /// Inverse of [`Dmi::encode`]; `None` for anything malformed or truncated.
    pub fn decode(b: &[u8]) -> Option<Dmi> {
        let mut d = Dmi::EMPTY;
        if b.len() < 3 { return None; }
        d.ver = u16::from_le_bytes([b[0], b[1]]);
        let fl = b[2];
        let mut o = 3;
        let mut take = |n: usize| -> Option<&[u8]> { let r = b.get(o..o + n)?; o += n; Some(r) };
        if fl & 1 != 0 { let mut u = [0u8; 16]; u.copy_from_slice(take(16)?); d.uuid = Some(u); }
        if fl & 2 != 0 { d.chassis_type = Some(take(1)?[0]); }
        if fl & 4 != 0 { let t = take(2)?; d.bios_rel = Some((t[0], t[1])); }
        if fl & 8 != 0 { let t = take(2)?; d.ec_rel = Some((t[0], t[1])); }
        for f in 0..NFIELDS {
            let n = take(1)?[0] as usize;
            if n == 0xFF { continue; }
            if n > MAXS { return None; }
            let v = take(n)?;
            d.s[f][..n].copy_from_slice(v);
            d.len[f] = n as u8;
            d.have[f] = true;
        }
        Some(d)
    }
}

/// Adopt the identity a previous kernel handed over through kexec (boot CPU, once, early). A blob
/// that does not decode is ignored: the nodes are then absent, as on a loader without SMBIOS.
pub fn set_carried(blob: &[u8]) {
    if let Some(d) = Dmi::decode(blob) {
        unsafe { *core::ptr::addr_of_mut!(DMI) = d; }
        READY.store(true, Ordering::Release);
    }
}

static mut DMI: Dmi = Dmi::EMPTY;
static READY: AtomicBool = AtomicBool::new(false);

/// Largest structure table read (real ones are a few KiB to ~64 KiB).
const MAX_TABLE: usize = 1 << 20;

/// Read the tables behind the entry points the bootloader reported (physical addresses).
/// `to_virt` maps a physical range to a readable address, or `None` when it is not mapped (nothing
/// is dereferenced then). Boot CPU, once, before anything reads [`get`].
///
/// # Safety
/// `to_virt` must return addresses valid for reads of the range.
pub unsafe fn init(e32: u64, e64: u64, to_virt: &dyn Fn(u64, usize) -> Option<u64>) {
    for ep in [e64, e32] {
        if ep == 0 { continue; }
        let Some(v) = to_virt(ep, 32) else { continue };
        let epb = core::slice::from_raw_parts(v as *const u8, 32);
        let Some((ver, addr, len)) = entry(epb) else { continue };
        if len == 0 || len > MAX_TABLE { continue; }
        let Some(tv) = to_virt(addr, len) else { continue };
        let t = core::slice::from_raw_parts(tv as *const u8, len);
        *core::ptr::addr_of_mut!(DMI) = parse(ver, t);
        READY.store(true, Ordering::Release);
        return;
    }
}

/// The identity strings, when the firmware reported SMBIOS.
pub fn get() -> Option<&'static Dmi> {
    if READY.load(Ordering::Acquire) { Some(unsafe { &*core::ptr::addr_of!(DMI) }) } else { None }
}
