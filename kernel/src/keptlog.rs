//! The end of the kernel log in RAM that a reset leaves alone (`klog.keep=1`, `kexec/prevlog.rs`): how a record looks and
//! which one the next boot takes.
//!
//! The area holds two slots, and a record is written into the older one: a reset in the middle of a write leaves the other
//! record whole. What a boot finds there is not trusted. It may be what another system or the firmware left, half of a record,
//! or bits that did not survive, so a record counts only with its magic, a length inside the slot and the checksum of header and
//! text.
//!
//! Slot: magic 8 bytes, sequence u32, text length u32, kind u32, CRC-32 u32 (of the 20 bytes before it and the text), zeros up
//! to 64, then the text. Little endian. Never on a disk.
//!
//! Only `core` is used here: `sched/edge-tests` runs this file on the host.

pub const AREA: usize = 64 * 1024;
pub const SLOT: usize = AREA / 2;
pub const HDR: usize = 64;
/// The most text a record holds.
pub const CAP: usize = SLOT - HDR;
const MAGIC: &[u8; 8] = b"LOSKEPT1";
const CRC_AT: usize = 20;

/// `crc(running value, bytes)`, the running value starts at 0.
pub type Crc = fn(u32, &[u8]) -> u32;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind { Shutdown = 1, Panic = 2 }

#[derive(PartialEq, Eq, Debug)]
pub struct Record<'a> {
    pub seq: u32,
    pub kind: Kind,
    /// Any bytes: [`printable`] before they go anywhere.
    pub text: &'a [u8],
}

/// Before the text of a slot changes: it holds no record from here on.
pub fn open(slot: &mut [u8]) { slot[..HDR].fill(0); }

/// The `len` bytes of text are in `slot`: make them a record.
pub fn seal(slot: &mut [u8], seq: u32, kind: Kind, len: usize, crc: Crc) {
    let len = len.min(CAP).min(slot.len() - HDR);
    slot[8..12].copy_from_slice(&seq.to_le_bytes());
    slot[12..16].copy_from_slice(&(len as u32).to_le_bytes());
    slot[16..20].copy_from_slice(&(kind as u32).to_le_bytes());
    slot[..8].copy_from_slice(MAGIC);
    let sum = crc(crc(0, &slot[..CRC_AT]), &slot[HDR..HDR + len]);
    slot[CRC_AT..CRC_AT + 4].copy_from_slice(&sum.to_le_bytes());
}

fn word(b: &[u8], at: usize) -> Option<u32> { Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?)) }

/// The record in `slot`, if it is one.
fn record(slot: &[u8], crc: Crc) -> Option<Record<'_>> {
    if slot.get(..8)? != MAGIC { return None; }
    let (seq, len) = (word(slot, 8)?, word(slot, 12)? as usize);
    let kind = match word(slot, 16)? { 1 => Kind::Shutdown, 2 => Kind::Panic, _ => return None };
    if len > CAP { return None; }
    let text = slot.get(HDR..HDR + len)?;
    if crc(crc(0, &slot[..CRC_AT]), text) != word(slot, CRC_AT)? { return None; }
    Some(Record { seq, kind, text })
}

/// The younger of the area's records. `area` may be shorter than [`AREA`] and hold anything.
pub fn newest(area: &[u8], crc: Crc) -> Option<Record<'_>> {
    let a = record(area.get(..SLOT).unwrap_or(area), crc);
    let b = area.get(SLOT..).and_then(|s| record(&s[..s.len().min(SLOT)], crc));
    match (a, b) {
        (Some(a), Some(b)) => Some(if b.seq.wrapping_sub(a.seq) as i32 > 0 { b } else { a }),
        (a, b) => a.or(b),
    }
}

/// What may reach a file or a terminal of a byte that came out of the area.
pub fn printable(b: u8) -> u8 { if matches!(b, b'\n' | b'\t' | 0x20..=0x7e) { b } else { b'?' } }
