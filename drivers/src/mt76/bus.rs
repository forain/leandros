// SPDX-License-Identifier: BSD-3-Clause-Clear
//! The two host-side seams of the MT7921 driver: register access (`Mmio`) and
//! device-visible memory (`DmaMem`). The real driver implements them over BAR0
//! and the below-4GiB DMA allocator; `sim.rs` implements the device side so
//! the same ring/MCU code runs against a mock (host tests, `mt7921.sim=1`).
//!
//! Addresses given to `Mmio` are BAR0 offsets, i.e. already remapped by the
//! driver (`__mt7921_reg_addr` / `mt7921_reg_map_l1`), exactly as Linux's
//! `bus_ops->rr/wr` see them.
//!
//! Licensed under the Clear BSD License like the rest of drivers/src/mt76/
//! (see LICENSE.mt76).

use alloc::vec::Vec;

/// 32-bit register access at a BAR0 offset. `&mut self` because reads of a
/// device have side effects (polling advances the mock's clock).
pub trait Mmio {
    fn rr(&mut self, addr: u32) -> u32;
    fn wr(&mut self, addr: u32, val: u32);
}

/// Memory the device can DMA to and from, addressed by bus address.
/// Both return false when the range is not backed (a DMA fault).
pub trait DmaMem {
    fn read(&self, addr: u64, out: &mut [u8]) -> bool;
    fn write(&mut self, addr: u64, data: &[u8]) -> bool;
}

/// One flat region of bus addresses `[base, base + len)`. Used by host tests
/// and by the in-kernel simulation.
pub struct FlatMem {
    base: u64,
    buf: Vec<u8>,
}

impl FlatMem {
    pub fn new(base: u64, len: usize) -> FlatMem {
        FlatMem { base, buf: alloc::vec![0u8; len] }
    }
    pub fn base(&self) -> u64 {
        self.base
    }
    pub fn len(&self) -> usize {
        self.buf.len()
    }
    fn range(&self, addr: u64, n: usize) -> Option<core::ops::Range<usize>> {
        let o = addr.checked_sub(self.base)? as usize;
        let e = o.checked_add(n)?;
        if e <= self.buf.len() {
            Some(o..e)
        } else {
            None
        }
    }
    pub fn rd32(&self, addr: u64) -> u32 {
        let mut b = [0u8; 4];
        self.read(addr, &mut b);
        u32::from_le_bytes(b)
    }
    pub fn wr32(&mut self, addr: u64, v: u32) {
        self.write(addr, &v.to_le_bytes());
    }
}

impl DmaMem for FlatMem {
    fn read(&self, addr: u64, out: &mut [u8]) -> bool {
        match self.range(addr, out.len()) {
            Some(r) => {
                out.copy_from_slice(&self.buf[r]);
                true
            }
            None => false,
        }
    }
    fn write(&mut self, addr: u64, data: &[u8]) -> bool {
        match self.range(addr, data.len()) {
            Some(r) => {
                self.buf[r].copy_from_slice(data);
                true
            }
            None => false,
        }
    }
}
