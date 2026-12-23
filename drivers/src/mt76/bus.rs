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

use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;

/// 32-bit register access at a BAR0 offset. `&mut self` because reads of a
/// device have side effects (polling advances the mock's clock).
pub trait Mmio {
    fn rr(&mut self, addr: u32) -> u32;
    fn wr(&mut self, addr: u32, val: u32);
    /// Called between two polls of the same register (the real bus sleeps or
    /// spins briefly; the mock advances its clock on every read, so the
    /// default does nothing).
    fn pause(&mut self) {}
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

/// Device-visible memory that can also hand out buffers. Every address is a
/// `u32`: the MT7921 DMA engine is used with a 32-bit mask (`dma_set_mask(32)`
/// in `mt7921/pci.c`), so rings, RX buffers and TX buffers must all sit below
/// 4 GiB (design risk R4). The real driver implements this over
/// `kmod-kapi` `alloc_below(order, 4 GiB)`.
pub trait DmaPool: DmaMem {
    /// Zeroed buffer of `len` bytes aligned to `align` (a power of two).
    fn alloc(&mut self, len: usize, align: usize) -> Option<u32>;
    fn free(&mut self, addr: u32, len: usize);
}

struct PoolInner {
    mem: FlatMem,
    /// Next never-used offset.
    bump: usize,
    /// Freed `(offset, len)` ranges, first fit.
    free: Vec<(usize, usize)>,
    live: usize,
}

/// A `FlatMem` with an allocator behind a shared handle: the mock device and
/// the driver each hold a clone and see the same bytes (host tests and the
/// in-kernel simulation).
#[derive(Clone)]
pub struct SharedMem(Rc<RefCell<PoolInner>>);

impl SharedMem {
    /// `[base, base + len)` must lie below 4 GiB.
    pub fn new(base: u64, len: usize) -> SharedMem {
        assert!(base + len as u64 <= 1 << 32, "DMA pool above 4 GiB");
        SharedMem(Rc::new(RefCell::new(PoolInner { mem: FlatMem::new(base, len), bump: 0, free: Vec::new(), live: 0 })))
    }
    /// Bytes currently allocated (leak checks).
    pub fn live_bytes(&self) -> usize {
        self.0.borrow().live
    }
    pub fn rd32(&self, addr: u64) -> u32 {
        self.0.borrow().mem.rd32(addr)
    }
    pub fn wr32(&self, addr: u64, v: u32) {
        self.0.borrow_mut().mem.wr32(addr, v)
    }
}

impl DmaMem for SharedMem {
    fn read(&self, addr: u64, out: &mut [u8]) -> bool {
        self.0.borrow().mem.read(addr, out)
    }
    fn write(&mut self, addr: u64, data: &[u8]) -> bool {
        self.0.borrow_mut().mem.write(addr, data)
    }
}

impl DmaPool for SharedMem {
    fn alloc(&mut self, len: usize, align: usize) -> Option<u32> {
        let mut g = self.0.borrow_mut();
        let base = g.mem.base();
        let len = len.max(1);
        let al = |o: usize| (o + align - 1) & !(align - 1);
        // first fit in the free list
        let mut hit = None;
        for (i, &(o, l)) in g.free.iter().enumerate() {
            let a = al(base as usize + o) - base as usize;
            if a + len <= o + l {
                hit = Some((i, a));
                break;
            }
        }
        let off = if let Some((i, a)) = hit {
            let (o, l) = g.free.remove(i);
            if a > o {
                g.free.push((o, a - o));
            }
            if a + len < o + l {
                g.free.push((a + len, o + l - (a + len)));
            }
            a
        } else {
            let a = al(base as usize + g.bump) - base as usize;
            if a + len > g.mem.len() {
                return None;
            }
            g.bump = a + len;
            a
        };
        g.mem.write(base + off as u64, &alloc::vec![0u8; len]);
        g.live += len;
        Some((base + off as u64) as u32)
    }
    fn free(&mut self, addr: u32, len: usize) {
        let mut g = self.0.borrow_mut();
        let off = addr as u64 - g.mem.base();
        g.live = g.live.saturating_sub(len.max(1));
        g.free.push((off as usize, len.max(1)));
    }
}

/// Physically contiguous blocks below 4 GiB, naturally aligned (the kernel's page allocator).
pub trait Pages {
    fn alloc(&mut self, order: usize) -> Option<u32>;
    fn free(&mut self, phys: u32, order: usize);
    /// CPU address of a block from `alloc`.
    fn ptr(&self, phys: u32) -> *mut u8;
}

const PAGE: usize = 4096;
const MIN_SHIFT: u32 = 6;
/// Buffer sizes 64 bytes to 64 KiB, one free list per power of two.
const CLASSES: usize = 11;

/// The real device's `DmaPool` over `Pages`. Freed buffers are kept for reuse;
/// the pages go back when the pool is dropped, which must be after the device
/// stopped DMA (`op::shutdown`, then bus mastering off).
pub struct PagePool<S: Pages> {
    src: S,
    /// Base address -> order.
    blocks: BTreeMap<u32, usize>,
    free: [Vec<u32>; CLASSES],
}

impl<S: Pages> PagePool<S> {
    pub fn new(src: S) -> PagePool<S> {
        PagePool { src, blocks: BTreeMap::new(), free: core::array::from_fn(|_| Vec::new()) }
    }

    fn class(len: usize) -> Option<usize> {
        let c = (len.max(1).checked_next_power_of_two()?.trailing_zeros().max(MIN_SHIFT) - MIN_SHIFT) as usize;
        (c < CLASSES).then_some(c)
    }

    /// The CPU address of `[addr, addr + len)` when one block holds all of it.
    fn at(&self, addr: u64, len: usize) -> Option<*mut u8> {
        let a = u32::try_from(addr).ok()?;
        let (&base, &order) = self.blocks.range(..=a).next_back()?;
        let off = (a - base) as usize;
        if off.checked_add(len)? > PAGE << order {
            return None;
        }
        // SAFETY: inside the block, whose memory is `PAGE << order` bytes long.
        Some(unsafe { self.src.ptr(base).add(off) })
    }
}

impl<S: Pages> Drop for PagePool<S> {
    fn drop(&mut self) {
        for (&base, &order) in self.blocks.iter() {
            self.src.free(base, order);
        }
    }
}

// The device writes this memory while we read it, so every access is volatile
// (by dword where the address allows it: a descriptor's DMA_DONE and its length
// are one dword) and a fence keeps a buffer's bytes behind its descriptor's.
impl<S: Pages> DmaMem for PagePool<S> {
    fn read(&self, addr: u64, out: &mut [u8]) -> bool {
        let Some(p) = self.at(addr, out.len()) else { return false };
        let words = if p as usize % 4 == 0 { out.len() / 4 } else { 0 };
        // SAFETY: `at` checked the range.
        unsafe {
            for i in 0..words {
                out[i * 4..i * 4 + 4].copy_from_slice(&(p as *const u32).add(i).read_volatile().to_ne_bytes());
            }
            for i in words * 4..out.len() {
                out[i] = p.add(i).read_volatile();
            }
        }
        core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
        true
    }
    fn write(&mut self, addr: u64, data: &[u8]) -> bool {
        let Some(p) = self.at(addr, data.len()) else { return false };
        let words = if p as usize % 4 == 0 { data.len() / 4 } else { 0 };
        // SAFETY: `at` checked the range.
        unsafe {
            for i in 0..words {
                let w = [data[i * 4], data[i * 4 + 1], data[i * 4 + 2], data[i * 4 + 3]];
                (p as *mut u32).add(i).write_volatile(u32::from_ne_bytes(w));
            }
            for i in words * 4..data.len() {
                p.add(i).write_volatile(data[i]);
            }
        }
        true
    }
}

impl<S: Pages> DmaPool for PagePool<S> {
    fn alloc(&mut self, len: usize, align: usize) -> Option<u32> {
        if align > 1 << MIN_SHIFT {
            return None; // `free` could not find the size class again
        }
        let c = Self::class(len)?;
        let size = 1usize << (c as u32 + MIN_SHIFT);
        if self.free[c].is_empty() {
            let order = (size.div_ceil(PAGE)).trailing_zeros() as usize;
            let base = self.src.alloc(order)?;
            self.blocks.insert(base, order);
            for i in (0..(PAGE << order) / size).rev() {
                self.free[c].push(base + (i * size) as u32);
            }
        }
        let a = self.free[c].pop()?;
        self.write(a as u64, &alloc::vec![0u8; size]); // bounded: the largest class of the pool
        Some(a)
    }
    fn free(&mut self, addr: u32, len: usize) {
        if let Some(c) = Self::class(len) {
            self.free[c].push(addr);
        }
    }
}
