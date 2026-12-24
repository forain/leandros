//! Which copy of a NAT or SIT block counts. Both tables are on the volume twice, and a checkpoint has one bit per block for the
//! copy that it uses (its version bitmaps). Everything here names a table block by the address of its copy 0; [`phys`] is where
//! it is read. A volume without a map uses copy 0 throughout.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

/// Where the tables are. SIT: the second half of the area is copy 1. NAT: the copies alternate segment by segment.
#[derive(Clone, Copy)]
pub(crate) struct Geo { pub sit: u64, pub sit_half: u64, pub nat: u64, pub nat_half: u64, pub bps: u64 }

/// A table block: its bit in the bitmap of its table.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Tab { Sit(usize), Nat(usize) }

impl Geo {
    /// The table block with its copy 0 at `blk`.
    pub fn tab(&self, blk: u64) -> Option<Tab> {
        if blk >= self.sit && blk < self.sit + self.sit_half { return Some(Tab::Sit((blk - self.sit) as usize)); }
        let r = blk.checked_sub(self.nat)?;
        if r >= 2 * self.nat_half || r % (2 * self.bps) >= self.bps { return None; }
        Some(Tab::Nat((r / (2 * self.bps) * self.bps + r % self.bps) as usize))
    }
    /// The address of copy `one` of the block with its copy 0 at `blk`.
    pub fn copy(&self, blk: u64, one: bool) -> u64 {
        match self.tab(blk) {
            Some(Tab::Sit(_)) if one => blk + self.sit_half,
            Some(Tab::Nat(_)) if one => blk + self.bps,
            _ => blk,
        }
    }
    /// The copy 0 address of what is at `at`; every other block is its own.
    pub fn home(&self, at: u64) -> u64 {
        if at >= self.sit + self.sit_half && at < self.sit + 2 * self.sit_half { return at - self.sit_half; }
        match at.checked_sub(self.nat) {
            Some(r) if r < 2 * self.nat_half && r % (2 * self.bps) >= self.bps => at - self.bps,
            _ => at,
        }
    }
}

/// The two version bitmaps, as they are in a checkpoint (the first block has the highest bit).
pub(crate) struct Bits { pub sit: Vec<u8>, pub nat: Vec<u8> }

impl Bits {
    pub fn new(g: &Geo) -> Option<Bits> {
        Some(Bits { sit: crate::zeroed((g.sit_half / 8) as usize)?, nat: crate::zeroed((g.nat_half / 8) as usize)? })
    }
    fn at(&self, t: Tab) -> (&[u8], usize) { match t { Tab::Sit(i) => (&self.sit, i), Tab::Nat(i) => (&self.nat, i) } }
    pub fn get(&self, t: Tab) -> bool { let (m, i) = self.at(t); m[i / 8] & (0x80 >> (i % 8)) != 0 }
    pub fn set(&mut self, t: Tab, one: bool) {
        let (m, i) = match t { Tab::Sit(i) => (&mut self.sit, i), Tab::Nat(i) => (&mut self.nat, i) };
        if one { m[i / 8] |= 0x80 >> (i % 8); } else { m[i / 8] &= !(0x80 >> (i % 8)); }
    }
    pub fn copy_from(&mut self, o: &Bits) { self.sit.copy_from_slice(&o.sit); self.nat.copy_from_slice(&o.nat); }
    pub fn dup(&self) -> Option<Bits> {
        let mut b = Bits { sit: crate::zeroed(self.sit.len())?, nat: crate::zeroed(self.nat.len())? };
        b.copy_from(self);
        Some(b)
    }
}

struct Map { dev: usize, geo: Geo, bits: Bits }
static MAPS: spin::Mutex<[Option<Map>; crate::MAX_MOUNTS]> = spin::Mutex::new([const { None }; crate::MAX_MOUNTS]);
static COUNT: AtomicUsize = AtomicUsize::new(0);

/// From now on the tables of `dev` are read as `bits` say. False: no place is free, and the volume must not be read.
#[must_use]
pub(crate) fn put(dev: usize, geo: Geo, bits: Bits) -> bool {
    drop_dev(dev);
    let mut m = MAPS.lock();
    // (there are as many places as mounts)
    let Some(e) = m.iter_mut().find(|e| e.is_none()) else { return false };
    *e = Some(Map { dev, geo, bits });
    COUNT.fetch_add(1, Ordering::Release);
    true
}

/// `dev` uses copy 0 throughout again.
pub(crate) fn drop_dev(dev: usize) {
    if COUNT.load(Ordering::Acquire) == 0 { return; }
    let old = MAPS.lock().iter_mut().find(|e| e.as_ref().is_some_and(|m| m.dev == dev)).and_then(|e| e.take());
    if old.is_some() { COUNT.fetch_sub(1, Ordering::Release); }
}

/// A checkpoint with these bitmaps is on the disk.
pub(crate) fn update(dev: usize, bits: &Bits) {
    if let Some(m) = MAPS.lock().iter_mut().flatten().find(|m| m.dev == dev) { m.bits.copy_from(bits); }
}

/// Where block `blk` of `dev` is read.
pub(crate) fn phys(dev: usize, blk: u64) -> u64 {
    if COUNT.load(Ordering::Acquire) == 0 { return blk; }
    let g = MAPS.lock();
    let Some(m) = g.iter().flatten().find(|m| m.dev == dev) else { return blk };
    match m.geo.tab(blk) { Some(t) => m.geo.copy(blk, m.bits.get(t)), None => blk }
}

/// Read the blocks from `blk` on, each from the copy that counts, with `read` for every run of adjacent blocks.
pub(crate) fn read(dev: usize, blk: u64, buf: &mut [u8], read: impl Fn(u64, &mut [u8]) -> bool) -> bool {
    if COUNT.load(Ordering::Acquire) == 0 { return read(blk, buf); }
    let n = buf.len() / crate::BLOCK_SIZE;
    let mut k = 0;
    while k < n {
        let at = phys(dev, blk + k as u64);
        let mut m = 1;
        while k + m < n && phys(dev, blk + (k + m) as u64) == at + m as u64 { m += 1; }
        if !read(at, &mut buf[k * crate::BLOCK_SIZE..(k + m) * crate::BLOCK_SIZE]) { return false; }
        k += m;
    }
    true
}

/// Bring every block of `dev` that counts in copy 1 to copy 0, on the disk, and use copy 0 from then on. The newest checkpoint does
/// not use the blocks written here, so it stays whole. False: a block could not be read or written; nothing has changed then.
pub(crate) fn to_copy0(dev: usize, read: impl Fn(u64, &mut [u8; crate::BLOCK_SIZE]) -> bool,
                       write: impl Fn(u64, &[u8; crate::BLOCK_SIZE]) -> bool, flush: impl Fn() -> bool) -> bool {
    let Some(geo) = MAPS.lock().iter().flatten().find(|m| m.dev == dev).map(|m| m.geo) else { return true };
    let mut b = [0u8; crate::BLOCK_SIZE];
    let nat = (0..geo.nat_half).map(|i| geo.nat + i / geo.bps * 2 * geo.bps + i % geo.bps);
    for blk in (geo.sit..geo.sit + geo.sit_half).chain(nat) {
        let at = phys(dev, blk);
        if at != blk && !(read(at, &mut b) && write(blk, &b)) { return false; }
    }
    if !flush() { return false; }
    drop_dev(dev);
    true
}
