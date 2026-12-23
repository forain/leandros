//! Stage-2 / nested translation table builder (4 KiB pages only), pure logic, shared by the AArch64
//! stage-2 format ([`Arm64S2`]) and the AMD SVM nested page table format ([`Npt4`], x86-64 4-level).
//!
//! The builder owns the tables through a [`FrameAlloc`]; nothing here touches
//! system registers or TLBs. The caller (kernel glue) invalidates the TLB with
//! `arch_aarch64::kvm::tlb` after anything that removes or downgrades a
//! mapping, and unpins the frames reported by [`Stage2::unmap`].
//!
//! Geometry (4 KiB granule, IPA size `ipa_bits` in 32..=48):
//!   * start level 2 for ipa_bits <= 34, level 1 for <= 43, else level 0;
//!   * the root is `2^(ipa_bits - bits_covered_by_one_start_table)` concatenated
//!     4 KiB pages (1 when the IPA space fits one table), which must be
//!     physically contiguous and aligned to their own size
//!     (40 bits: level 1, two pages, T0SZ 24, SL0 = 1).
//!
//! AArch64 leaf descriptors: bits[1:0]=0b11, MemAttr[5:2] (0b1111 Normal WB, 0b0001
//! Device-nGnRE), S2AP[7:6], SH[9:8]=IS for Normal, AF[10]=1, XN[54].

pub const PAGE_SIZE: u64 = 4096;
const ENTRIES: usize = 512;
const ADDR_MASK: u64 = 0x0000_FFFF_FFFF_F000;

pub const DESC_VALID: u64 = 1 << 0;
pub const DESC_TABLE: u64 = 1 << 1; // with VALID: table (L0-L2) or page (L3)
pub const DESC_AF: u64 = 1 << 10;
pub const DESC_XN: u64 = 1 << 54;
/// Software bit (55): the leaf was writable and dirty logging write-protected it, so a write
/// fault may restore write in place (Linux relaxes the permission) instead of re-pinning.
pub const DESC_SW_WP: u64 = 1 << 55;
pub const S2AP_SHIFT: u32 = 6;
pub const SH_SHIFT: u32 = 8;
pub const SH_INNER: u64 = 0b11;
pub const MEMATTR_SHIFT: u32 = 2;
pub const MEMATTR_NORMAL_WB: u64 = 0b1111;
pub const MEMATTR_DEVICE_NGNRE: u64 = 0b0001;

/// Access permission of a stage-2 leaf. `read` must be set for any mapping
/// (S2AP cannot express write-only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Perm {
    pub read: bool,
    pub write: bool,
    pub exec: bool,
}

impl Perm {
    pub const RO: Perm = Perm { read: true, write: false, exec: false };
    pub const RW: Perm = Perm { read: true, write: true, exec: false };
    pub const RX: Perm = Perm { read: true, write: false, exec: true };
    pub const RWX: Perm = Perm { read: true, write: true, exec: true };

    fn s2ap(self) -> u64 {
        (self.read as u64) | ((self.write as u64) << 1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attr {
    Normal,
    Device,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum S2Err {
    /// `ipa_bits` outside 32..=48.
    BadIpaBits,
    /// ipa/pa/len not page aligned.
    Unaligned,
    /// ipa beyond the configured IPA size.
    IpaRange,
    /// pa beyond 48 bits.
    PaRange,
    /// Perm without read, or exec on Device memory.
    BadPerm,
    /// Frame allocator exhausted.
    NoMem,
    /// A different frame is already mapped at this IPA (unmap it first).
    Exists,
    /// Allocator returned a root that is not aligned to its own size.
    RootAlign,
}

/// Table frame allocator. `ptr(pa)` must give a writable pointer to a frame
/// previously returned by `alloc_zeroed`/`alloc_zeroed_pages`.
pub trait FrameAlloc {
    /// One zeroed 4 KiB frame: (physical address, pointer to its 512 entries).
    fn alloc_zeroed(&mut self) -> Option<(u64, *mut u64)>;
    fn free(&mut self, pa: u64);
    /// Pointer to the entries of table frame `pa`.
    fn ptr(&self, pa: u64) -> *mut u64;
    /// `n` (power of two) physically contiguous zeroed frames aligned to
    /// `n * 4 KiB`. Only needed for concatenated roots (n > 1).
    fn alloc_zeroed_pages(&mut self, n: usize) -> Option<(u64, *mut u64)> {
        if n == 1 { self.alloc_zeroed() } else { None }
    }
    fn free_pages(&mut self, pa: u64, n: usize) {
        if n == 1 { self.free(pa) }
    }
}

/// Geometry derived from the IPA size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub ipa_bits: u32,
    /// First level walked (0, 1 or 2).
    pub start_level: u32,
    /// Concatenated root pages (power of two, 1..=16).
    pub root_pages: usize,
}

impl Geometry {
    pub fn new(ipa_bits: u32) -> Result<Geometry, S2Err> {
        if !(32..=48).contains(&ipa_bits) {
            return Err(S2Err::BadIpaBits);
        }
        let start_level = if ipa_bits <= 34 { 2 } else if ipa_bits <= 43 { 1 } else { 0 };
        let covered = 12 + 9 * (4 - start_level); // bits one start table spans
        let root_pages = if ipa_bits > covered { 1usize << (ipa_bits - covered) } else { 1 };
        Ok(Geometry { ipa_bits, start_level, root_pages })
    }

    /// VTCR_EL2.SL0 encoding for the 4 KiB granule.
    pub fn sl0(&self) -> u64 {
        match self.start_level { 2 => 0b00, 1 => 0b01, _ => 0b10 }
    }
}

/// A table entry format: everything that differs between the AArch64 stage-2 descriptors and the
/// x86-64 nested page table entries. The walker ([`Stage2`]) is shared; all levels are 9-bit, 4 KiB pages.
pub trait PteFormat: 'static {
    /// Physical address bits a leaf may point at.
    const PA_BITS: u32;
    /// Walk geometry for `ipa_bits`.
    fn geometry(ipa_bits: u32) -> Result<Geometry, S2Err>;
    fn is_valid(e: u64) -> bool;
    fn addr(e: u64) -> u64;
    /// Non-leaf entry pointing at the table frame `pa`.
    fn table_desc(pa: u64) -> u64;
    fn leaf_desc(pa: u64, perm: Perm, attr: Attr) -> u64;
    fn perm(d: u64) -> Perm;
    /// `d` with `perm` applied (keeps the address, attribute and software bits; clears the
    /// write-protect tag when `perm.write`). None when the combination is invalid for the attribute.
    fn set_perm(d: u64, perm: Perm) -> Option<u64>;
    /// Dirty logging: drop write and tag the leaf. None when it was not writable.
    fn write_protect(d: u64) -> Option<u64>;
    /// Undo `write_protect`. None when the leaf was not tagged.
    fn relax_write(d: u64) -> Option<u64>;
    /// A leaf that maps [`BLOCK_SIZE`] of normal memory from one entry of level 2. None: this format has no blocks here.
    fn block_desc(_pa: u64, _perm: Perm) -> Option<u64> { None }
    /// Is the valid level-2 entry `e` such a leaf?
    fn is_block(_e: u64) -> bool { false }
}

/// Size of a block: a leaf one level above the pages.
pub const BLOCK_SIZE: u64 = 2 << 20;
/// Pages of a block.
pub const BLOCK_PAGES: usize = (BLOCK_SIZE / PAGE_SIZE) as usize;
/// Set in the address an unmap reports for a block: the pages from the address without it on, [`BLOCK_PAGES`] of them.
pub const BLOCK_TAG: u64 = 1;

/// AArch64 stage-2 descriptors (4 KiB granule).
pub struct Arm64S2;

impl PteFormat for Arm64S2 {
    const PA_BITS: u32 = 48;
    fn geometry(ipa_bits: u32) -> Result<Geometry, S2Err> { Geometry::new(ipa_bits) }
    fn is_valid(e: u64) -> bool { e & DESC_VALID != 0 }
    fn addr(e: u64) -> u64 { e & ADDR_MASK }
    fn table_desc(pa: u64) -> u64 { pa | DESC_VALID | DESC_TABLE }
    fn leaf_desc(pa: u64, perm: Perm, attr: Attr) -> u64 {
        let mut d = (pa & ADDR_MASK) | DESC_VALID | DESC_TABLE | DESC_AF | (perm.s2ap() << S2AP_SHIFT);
        match attr {
            Attr::Normal => {
                d |= (MEMATTR_NORMAL_WB << MEMATTR_SHIFT) | (SH_INNER << SH_SHIFT);
            }
            Attr::Device => d |= MEMATTR_DEVICE_NGNRE << MEMATTR_SHIFT,
        }
        if !perm.exec { d |= DESC_XN; }
        d
    }
    fn perm(d: u64) -> Perm {
        let s2ap = (d >> S2AP_SHIFT) & 0b11;
        Perm { read: s2ap & 1 != 0, write: s2ap & 2 != 0, exec: d & DESC_XN == 0 }
    }
    fn set_perm(d: u64, perm: Perm) -> Option<u64> {
        if !perm.read { return None; }
        let device = (d >> MEMATTR_SHIFT) & 0xF == MEMATTR_DEVICE_NGNRE;
        if device && perm.exec { return None; }
        Some((d & !((0b11 << S2AP_SHIFT) | DESC_XN | if perm.write { DESC_SW_WP } else { 0 }))
            | (perm.s2ap() << S2AP_SHIFT)
            | if perm.exec { 0 } else { DESC_XN })
    }
    fn write_protect(d: u64) -> Option<u64> {
        if (d >> S2AP_SHIFT) & 0b10 == 0 { return None; }
        Some((d & !(0b10 << S2AP_SHIFT)) | DESC_SW_WP)
    }
    fn relax_write(d: u64) -> Option<u64> {
        if d & DESC_SW_WP == 0 { return None; }
        Some((d & !DESC_SW_WP) | (0b10 << S2AP_SHIFT))
    }
}

/// x86-64 nested page table entry bits (AMD APM Vol. 2 15.25.5: the NPT uses the host long-mode
/// format; guest accesses are checked as user accesses, so U/S must be set at every level).
pub const NPT_P: u64 = 1 << 0;
pub const NPT_RW: u64 = 1 << 1;
pub const NPT_US: u64 = 1 << 2;
pub const NPT_PWT: u64 = 1 << 3;
pub const NPT_PCD: u64 = 1 << 4;
pub const NPT_A: u64 = 1 << 5;
pub const NPT_D: u64 = 1 << 6;
/// Software bit (9): the leaf was writable and dirty logging write-protected it.
pub const NPT_SW_WP: u64 = 1 << 9;
/// A level-2 entry that is a 2 MiB leaf.
pub const NPT_PS: u64 = 1 << 7;
pub const NPT_NX: u64 = 1 << 63;
const NPT_ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;

/// x86-64 4-level nested page table (4 KiB leaves and 2 MiB blocks; no 1 GiB pages, no 5-level).
/// Table entries are fully permissive (permissions combine across levels, so the leaf decides).
/// Normal memory is write-back (PAT index 0 at the nested level; the guest PAT then refines it
/// through gPAT), Device is uncached (PWT|PCD). Read is always granted: NPT cannot express
/// write-only or execute-only, and `Perm::read` must be set like on aarch64.
pub struct Npt4;

impl PteFormat for Npt4 {
    const PA_BITS: u32 = 52;
    /// GPAs are capped at 48 bits (4 levels), floor 32 like the aarch64 side.
    fn geometry(ipa_bits: u32) -> Result<Geometry, S2Err> {
        if !(32..=48).contains(&ipa_bits) { return Err(S2Err::BadIpaBits); }
        Ok(Geometry { ipa_bits, start_level: 0, root_pages: 1 })
    }
    fn is_valid(e: u64) -> bool { e & NPT_P != 0 }
    fn addr(e: u64) -> u64 { e & NPT_ADDR_MASK }
    fn table_desc(pa: u64) -> u64 { pa | NPT_P | NPT_RW | NPT_US | NPT_A }
    fn leaf_desc(pa: u64, perm: Perm, attr: Attr) -> u64 {
        let mut d = (pa & NPT_ADDR_MASK) | NPT_P | NPT_US | NPT_A;
        if perm.write { d |= NPT_RW; }
        if !perm.exec { d |= NPT_NX; }
        if attr == Attr::Device { d |= NPT_PWT | NPT_PCD; }
        d
    }
    fn perm(d: u64) -> Perm { Perm { read: true, write: d & NPT_RW != 0, exec: d & NPT_NX == 0 } }
    fn set_perm(d: u64, perm: Perm) -> Option<u64> {
        if !perm.read { return None; }
        if d & NPT_PCD != 0 && perm.exec { return None; }
        let mut n = d & !(NPT_RW | NPT_NX | if perm.write { NPT_SW_WP } else { 0 });
        if perm.write { n |= NPT_RW; }
        if !perm.exec { n |= NPT_NX; }
        Some(n)
    }
    fn write_protect(d: u64) -> Option<u64> {
        if d & NPT_RW == 0 { return None; }
        Some((d & !NPT_RW) | NPT_SW_WP)
    }
    fn relax_write(d: u64) -> Option<u64> {
        if d & NPT_SW_WP == 0 { return None; }
        Some((d & !NPT_SW_WP) | NPT_RW)
    }
    fn block_desc(pa: u64, perm: Perm) -> Option<u64> { Some(Self::leaf_desc(pa, perm, Attr::Normal) | NPT_PS) }
    fn is_block(e: u64) -> bool { e & NPT_PS != 0 }
}

/// Fault information of a nested page fault (#NPF, exit code 0x400): EXITINFO1 and EXITINFO2
/// (AMD APM Vol. 2 15.25.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Npf {
    /// Faulting guest-physical address (EXITINFO2).
    pub gpa: u64,
    pub write: bool,
    /// The access was an instruction fetch.
    pub exec: bool,
    /// The page was present: a permission violation (else not present).
    pub present: bool,
    /// Reserved bit set in a nested table entry.
    pub rsvd: bool,
    /// The fault hit the final guest-physical translation of the access.
    pub final_gpa: bool,
    /// The fault hit the guest's own page-table walk.
    pub guest_pt: bool,
}

impl Npf {
    pub fn decode(info1: u64, info2: u64) -> Npf {
        Npf {
            gpa: info2,
            present: info1 & 1 != 0,
            write: info1 & 2 != 0,
            rsvd: info1 & (1 << 3) != 0,
            exec: info1 & (1 << 4) != 0,
            final_gpa: info1 & (1 << 32) != 0,
            guest_pt: info1 & (1 << 33) != 0,
        }
    }
    /// `s1ptw` argument of `Vm::fault`: `Some(translation_fault)` for a fault during the guest's
    /// own table walk (a walk write is the accessed/dirty update), None for a normal access.
    pub fn s1ptw(&self) -> Option<bool> {
        if self.guest_pt && !self.final_gpa { Some(!self.present) } else { None }
    }
}

/// Size in bytes of the range one entry of `level` covers.
const fn level_span(level: u32) -> u64 {
    1u64 << (12 + 9 * (3 - level))
}

/// Table frames that [`Stage2::unmap_keep`] took out of the tree. A CPU may still walk them through what its TLB holds of the
/// levels above, so they go back with [`Stage2::free_tables`], after the TLB flush.
#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub struct Tables(u64);
impl Tables {
    /// None were taken out.
    pub fn is_empty(&self) -> bool { self.0 == 0 }
}

pub struct Stage2<A: FrameAlloc, F: PteFormat = Arm64S2> {
    alloc: A,
    /// List of the frames taken out by the unmap that runs. Each is empty but for its first entry, which has the address of
    /// the next one: a page address is an invalid entry, so a CPU that looks finds nothing mapped.
    dead: u64,
    geo: Geometry,
    root_pa: u64,
    root: *mut u64,
    /// Number of mapped pages, those of blocks included (for tests and `is_empty`).
    leaves: usize,
    _f: core::marker::PhantomData<F>,
}

// The raw pointers refer to frames owned by `alloc`.
unsafe impl<A: FrameAlloc + Send, F: PteFormat> Send for Stage2<A, F> {}

impl<A: FrameAlloc, F: PteFormat> Stage2<A, F> {
    pub fn new(mut alloc: A, ipa_bits: u32) -> Result<Self, (S2Err, A)> {
        let geo = match F::geometry(ipa_bits) { Ok(g) => g, Err(e) => return Err((e, alloc)) };
        let (pa, p) = match alloc.alloc_zeroed_pages(geo.root_pages) {
            Some(x) => x,
            None => return Err((S2Err::NoMem, alloc)),
        };
        if pa % (geo.root_pages as u64 * PAGE_SIZE) != 0 {
            alloc.free_pages(pa, geo.root_pages);
            return Err((S2Err::RootAlign, alloc));
        }
        Ok(Stage2 { alloc, dead: 0, geo, root_pa: pa, root: p, leaves: 0, _f: core::marker::PhantomData })
    }

    pub fn geometry(&self) -> Geometry { self.geo }
    pub fn leaf_count(&self) -> usize { self.leaves }
    pub fn allocator(&self) -> &A { &self.alloc }
    pub fn allocator_mut(&mut self) -> &mut A { &mut self.alloc }

    /// Physical address of the root table (VTTBR_EL2.BADDR / VMCB N_CR3).
    pub fn root_pa(&self) -> u64 { self.root_pa }

    fn root_index(&self, ipa: u64) -> usize {
        let shift = 12 + 9 * (3 - self.geo.start_level);
        ((ipa >> shift) as usize) & (self.geo.root_pages * ENTRIES - 1)
    }

    /// Map one 4 KiB page. Mapping the same `pa` again updates permission and
    /// attribute (a downgrade needs a TLB invalidation by the caller); a
    /// different `pa` at a valid IPA is [`S2Err::Exists`].
    pub fn map(&mut self, ipa: u64, pa: u64, perm: Perm, attr: Attr) -> Result<(), S2Err> {
        if ipa % PAGE_SIZE != 0 || pa % PAGE_SIZE != 0 { return Err(S2Err::Unaligned); }
        if ipa >> self.geo.ipa_bits != 0 { return Err(S2Err::IpaRange); }
        if pa >> F::PA_BITS != 0 { return Err(S2Err::PaRange); }
        if !perm.read || (perm.exec && attr == Attr::Device) { return Err(S2Err::BadPerm); }

        let mut table = self.root;
        let mut idx = self.root_index(ipa);
        for level in self.geo.start_level..3 {
            let e = unsafe { table.add(idx).read_volatile() };
            let next = if F::is_valid(e) {
                if level == 2 && F::is_block(e) { return Err(S2Err::Exists); }
                self.alloc.ptr(F::addr(e))
            } else {
                let (npa, np) = self.alloc.alloc_zeroed().ok_or(S2Err::NoMem)?;
                unsafe { table.add(idx).write_volatile(F::table_desc(npa)); }
                np
            };
            table = next;
            idx = ((ipa >> (12 + 9 * (2 - level))) as usize) & (ENTRIES - 1);
        }
        let old = unsafe { table.add(idx).read_volatile() };
        if F::is_valid(old) {
            if F::addr(old) != pa { return Err(S2Err::Exists); }
        } else {
            self.leaves += 1;
        }
        unsafe { table.add(idx).write_volatile(F::leaf_desc(pa, perm, attr)); }
        Ok(())
    }

    /// Map a block of normal memory. [`S2Err::Exists`] when anything is mapped in its range, [`S2Err::BadPerm`] for a format
    /// without blocks.
    pub fn map_block(&mut self, ipa: u64, pa: u64, perm: Perm) -> Result<(), S2Err> {
        if ipa % BLOCK_SIZE != 0 || pa % BLOCK_SIZE != 0 { return Err(S2Err::Unaligned); }
        if ipa >> self.geo.ipa_bits != 0 { return Err(S2Err::IpaRange); }
        if pa >> F::PA_BITS != 0 { return Err(S2Err::PaRange); }
        if !perm.read { return Err(S2Err::BadPerm); }
        let desc = F::block_desc(pa, perm).ok_or(S2Err::BadPerm)?;
        let mut table = self.root;
        let mut idx = self.root_index(ipa);
        for level in self.geo.start_level..2 {
            let e = unsafe { table.add(idx).read_volatile() };
            let next = if F::is_valid(e) {
                self.alloc.ptr(F::addr(e))
            } else {
                let (npa, np) = self.alloc.alloc_zeroed().ok_or(S2Err::NoMem)?;
                unsafe { table.add(idx).write_volatile(F::table_desc(npa)); }
                np
            };
            table = next;
            idx = ((ipa >> (12 + 9 * (2 - level))) as usize) & (ENTRIES - 1);
        }
        // A table is never empty (an unmap takes it out), so a valid entry means pages in the range.
        if F::is_valid(unsafe { table.add(idx).read_volatile() }) { return Err(S2Err::Exists); }
        unsafe { table.add(idx).write_volatile(desc); }
        self.leaves += BLOCK_PAGES;
        Ok(())
    }

    /// Is nothing mapped in the block around `ipa`? Then [`Stage2::map_block`] can take it. Reads one entry per level.
    pub fn block_free(&self, ipa: u64) -> bool {
        if ipa >> self.geo.ipa_bits != 0 { return false; }
        let mut table = self.root;
        let mut idx = self.root_index(ipa);
        for level in self.geo.start_level..2 {
            let e = unsafe { table.add(idx).read_volatile() };
            if !F::is_valid(e) { return true; }
            table = self.alloc.ptr(F::addr(e));
            idx = ((ipa >> (12 + 9 * (2 - level))) as usize) & (ENTRIES - 1);
        }
        !F::is_valid(unsafe { table.add(idx).read_volatile() })
    }

    /// Raw leaf descriptor for `ipa`, if mapped.
    pub fn walk_desc(&self, ipa: u64) -> Option<u64> { self.find(ipa).map(|(d, _, _)| d) }

    /// The leaf that maps `ipa`: its descriptor, its place, and whether it is a block.
    fn find(&self, ipa: u64) -> Option<(u64, *mut u64, bool)> {
        if ipa >> self.geo.ipa_bits != 0 { return None; }
        let mut table = self.root;
        let mut idx = self.root_index(ipa);
        for level in self.geo.start_level..3 {
            let e = unsafe { table.add(idx).read_volatile() };
            if !F::is_valid(e) { return None; }
            if level == 2 && F::is_block(e) { return Some((e, unsafe { table.add(idx) }, true)); }
            table = self.alloc.ptr(F::addr(e));
            idx = ((ipa >> (12 + 9 * (2 - level))) as usize) & (ENTRIES - 1);
        }
        let e = unsafe { table.add(idx).read_volatile() };
        if F::is_valid(e) { Some((e, unsafe { table.add(idx) }, false)) } else { None }
    }

    /// Translate `ipa` (any byte): the page's PA plus the in-page offset, and
    /// its permission.
    pub fn walk(&self, ipa: u64) -> Option<(u64, Perm)> {
        let (d, _, block) = self.find(ipa)?;
        Some((F::addr(d) | (ipa & (if block { BLOCK_SIZE } else { PAGE_SIZE } - 1)), F::perm(d)))
    }

    /// Physical addresses of the pages mapped in `[ipa, end)`, at most `out.len()`. Returns how many, and the address to go on
    /// from (`>= end` when done). One call looks at a bounded number of entries, so it may be made under a spin lock.
    pub fn leaves(&self, mut ipa: u64, end: u64, out: &mut [u64]) -> (usize, u64) {
        let end = end.min(1u64 << self.geo.ipa_bits);
        let mut n = 0;
        for _ in 0..512 {
            if ipa >= end || n == out.len() { break; }
            let mut table = self.root;
            let mut idx = self.root_index(ipa);
            let mut level = self.geo.start_level;
            loop {
                let e = unsafe { table.add(idx).read_volatile() };
                if !F::is_valid(e) { break; }
                if level == 3 { out[n] = F::addr(e); n += 1; break; }
                // The pages of a block, one by one.
                if level == 2 && F::is_block(e) { out[n] = F::addr(e) | (ipa & (BLOCK_SIZE - PAGE_SIZE)); n += 1; level = 3; break; }
                table = self.alloc.ptr(F::addr(e));
                idx = ((ipa >> (12 + 9 * (2 - level))) as usize) & (ENTRIES - 1);
                level += 1;
            }
            // Past the page, or past the whole empty subtree.
            ipa = (ipa | (level_span(level) - 1)) + 1;
        }
        (n, if ipa >= end { u64::MAX } else { ipa })
    }

    /// Change the permission of an existing leaf (e.g. grant X lazily).
    /// Returns false when `ipa` is unmapped or exec is requested on Device, and for write on a block that has it not: dirty
    /// logging took it away, and the log counts pages.
    /// Removing rights needs a TLB invalidation by the caller.
    pub fn protect(&mut self, ipa: u64, perm: Perm) -> bool {
        let Some((d, at, block)) = self.find(ipa) else { return false };
        if block && perm.write && !F::perm(d).write { return false; }
        let Some(nd) = F::set_perm(d, perm) else { return false };
        unsafe { at.write_volatile(nd); }
        true
    }

    /// Drop the write permission of every writable leaf in `[ipa, ipa+len)`
    /// (dirty logging) and tag it `DESC_SW_WP`. Returns how many leaves were
    /// downgraded; the caller must invalidate the TLB when it is non-zero.
    /// Walks table by table, so an unmapped 2 MiB / 1 GiB subtree costs one
    /// descriptor read. A block that the range touches is protected as a whole and counts as one leaf; the write that comes
    /// drops it, and its pages are mapped one by one.
    pub fn write_protect_range(&mut self, ipa: u64, len: u64) -> usize {
        let limit = 1u64 << self.geo.ipa_bits;
        let start = ipa & !(PAGE_SIZE - 1);
        let end = ipa.saturating_add(len).min(limit);
        if start >= end { return 0; }
        let sl = self.geo.start_level;
        let root_span = level_span(sl);
        let n = self.geo.root_pages * ENTRIES;
        let (mut i, last) = (self.root_index(start), self.root_index(end - 1));
        let mut cnt = 0;
        while i <= last && i < n {
            let e = unsafe { self.root.add(i).read_volatile() };
            if F::is_valid(e) { cnt += self.wp_table(F::addr(e), sl + 1, i as u64 * root_span, start, end); }
            i += 1;
        }
        cnt
    }

    fn wp_table(&mut self, pa: u64, level: u32, base: u64, start: u64, end: u64) -> usize {
        let table = self.alloc.ptr(pa);
        let span = level_span(level);
        let first = if start > base { ((start - base) / span) as usize } else { 0 };
        let mut cnt = 0;
        for i in first..ENTRIES {
            let eb = base + i as u64 * span;
            if eb >= end { break; }
            let e = unsafe { table.add(i).read_volatile() };
            if !F::is_valid(e) { continue; }
            if level == 3 || (level == 2 && F::is_block(e)) {
                if let Some(n) = F::write_protect(e) {
                    unsafe { table.add(i).write_volatile(n); }
                    cnt += 1;
                }
            } else {
                cnt += self.wp_table(F::addr(e), level + 1, eb, start, end);
            }
        }
        cnt
    }

    /// Restore write on a leaf that dirty logging write-protected (`DESC_SW_WP`), in place.
    /// False when `ipa` is unmapped, the leaf was never writable, or it is a block (the caller unmaps it). The caller
    /// invalidates the TLB.
    pub fn relax_write(&mut self, ipa: u64) -> bool {
        let Some((d, at, false)) = self.find(ipa) else { return false };
        let Some(nd) = F::relax_write(d) else { return false };
        unsafe { at.write_volatile(nd); }
        true
    }

    /// [`unmap_keep`](Self::unmap_keep) for tables that no CPU uses: the empty ones are freed at once.
    pub fn unmap(&mut self, ipa: u64, len: u64, f: impl FnMut(u64)) -> usize {
        let (n, t) = self.unmap_keep(ipa, len, f);
        self.free_tables(t);
        n
    }

    /// Free tables that were taken out before the last TLB flush.
    pub fn free_tables(&mut self, t: Tables) {
        let mut pa = t.0;
        while pa != 0 {
            let next = unsafe { self.alloc.ptr(pa).read_volatile() };
            self.alloc.free(pa);
            pa = next;
        }
    }

    /// Unmap `[ipa, ipa+len)` (page aligned; clamped to the IPA space),
    /// calling `f(pa)` for every page that was mapped (a block that the range
    /// touches goes as a whole and is one call, see [`BLOCK_TAG`]: a split
    /// would need memory, and the guest maps again what it uses), and take out the table
    /// frames that became empty (never the root). Returns the page count and
    /// the tables. The caller must invalidate the TLB for the range before it
    /// reuses or frees the frames reported to `f` or the tables, also when
    /// there were only tables.
    pub fn unmap_keep(&mut self, ipa: u64, len: u64, mut f: impl FnMut(u64)) -> (usize, Tables) {
        if len == 0 || ipa % PAGE_SIZE != 0 { return (0, Tables(0)); }
        let limit = 1u64 << self.geo.ipa_bits;
        if ipa >= limit { return (0, Tables(0)); }
        let end = ipa.saturating_add(len).min(limit);
        let end = (end + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        let mut count = 0usize;
        let sl = self.geo.start_level;
        let root_span = level_span(sl);
        let n = self.geo.root_pages * ENTRIES;
        let mut i = self.root_index(ipa);
        let last = self.root_index(end - 1);
        while i <= last && i < n {
            let base = i as u64 * root_span;
            let e = unsafe { self.root.add(i).read_volatile() };
            if F::is_valid(e) {
                let child_pa = F::addr(e);
                let empty = self.unmap_table(child_pa, sl + 1, base, ipa, end, &mut f, &mut count);
                if empty {
                    unsafe { self.root.add(i).write_volatile(0); }
                    self.take_out(child_pa);
                }
            }
            i += 1;
        }
        self.leaves -= count;
        (count, Tables(core::mem::take(&mut self.dead)))
    }

    fn take_out(&mut self, pa: u64) {
        unsafe { self.alloc.ptr(pa).write_volatile(self.dead); }
        self.dead = pa;
    }

    /// Returns true when the table at `pa` is entirely empty afterwards.
    fn unmap_table(&mut self, pa: u64, level: u32, base: u64, start: u64, end: u64,
                   f: &mut impl FnMut(u64), count: &mut usize) -> bool {
        let table = self.alloc.ptr(pa);
        let span = level_span(level);
        let mut any_left = false;
        for i in 0..ENTRIES {
            let eb = base + i as u64 * span;
            let e = unsafe { table.add(i).read_volatile() };
            if !F::is_valid(e) { continue; }
            if eb + span <= start || eb >= end { any_left = true; continue; }
            if level == 3 {
                unsafe { table.add(i).write_volatile(0); }
                f(F::addr(e));
                *count += 1;
            } else if level == 2 && F::is_block(e) {
                unsafe { table.add(i).write_volatile(0); }
                f(F::addr(e) | BLOCK_TAG);
                *count += BLOCK_PAGES;
            } else {
                let child = F::addr(e);
                if self.unmap_table(child, level + 1, eb, start, end, f, count) {
                    unsafe { table.add(i).write_volatile(0); }
                    self.take_out(child);
                } else {
                    any_left = true;
                }
            }
        }
        !any_left
    }

    /// Unmap everything (VM destroy), reporting every mapped page to `f`.
    pub fn unmap_all(&mut self, f: impl FnMut(u64)) -> usize {
        self.unmap(0, 1u64 << self.geo.ipa_bits, f)
    }
}

impl<A: FrameAlloc> Stage2<A, Arm64S2> {
    /// Physical address of the root table, for VTTBR_EL2.BADDR.
    pub fn vttbr_baddr(&self) -> u64 { self.root_pa }

    /// VTTBR_EL2 value for `vmid` (16-bit VMID field when VTCR.VS is set,
    /// 8-bit otherwise; the caller guarantees the vmid fits).
    pub fn vttbr(&self, vmid: u16) -> u64 { self.root_pa | ((vmid as u64) << 48) }

    /// VTCR_EL2 for this geometry. `parange` is ID_AA64MMFR0_EL1.PARange
    /// (0..=6); `vmid16` sets VS (needs ID_AA64MMFR1_EL1.VMIDBits == 2).
    pub fn vtcr_with(&self, parange: u64, vmid16: bool) -> u64 {
        let t0sz = (64 - self.geo.ipa_bits) as u64;
        t0sz
            | (self.geo.sl0() << 6)
            | (0b01 << 8)   // IRGN0 WB RA WA
            | (0b01 << 10)  // ORGN0 WB RA WA
            | (0b11 << 12)  // SH0 inner shareable
            | (0b00 << 14)  // TG0 4 KiB
            | (parange.min(6) << 16) // PS
            | ((vmid16 as u64) << 19) // VS
            | (1u64 << 31)  // RES1
    }

    /// [`vtcr_with`](Self::vtcr_with) with an 8-bit VMID.
    pub fn vtcr(&self, parange: u64) -> u64 { self.vtcr_with(parange, false) }
}

impl<A: FrameAlloc, F: PteFormat> Drop for Stage2<A, F> {
    fn drop(&mut self) {
        // Frees every table; pages still mapped are NOT reported (the caller
        // is expected to have run `unmap_all` to unpin them first).
        self.unmap_all(|_| {});
        self.alloc.free_pages(self.root_pa, self.geo.root_pages);
    }
}
