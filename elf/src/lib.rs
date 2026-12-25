//! ELF64 loader — parse and map an ELF executable into an `AddressSpace`.
//!
//! Handles both `ET_EXEC` (fixed-address) and `ET_DYN` (position-independent)
//! images.  The caller passes a load `bias`: `0` for `ET_EXEC` (so every
//! `p_vaddr` maps literally, exactly as before), a non-zero base for `ET_DYN`
//! (PIE main executables and the dynamic interpreter).  musl self-relocates —
//! the loader applies no relocations; it only maps segments at the bias, and
//! reports `e_type` and any `PT_INTERP` path so the kernel can load the
//! interpreter and build the correct auxiliary vector.
//!
//! # Usage
//!
//! ```no_run
//! let entry = elf::load(elf_bytes, &mut addr_space)?;
//! ```
//!
//! After a successful return, every PT_LOAD segment is mapped into
//! `addr_space` with the correct protection flags, segment data is copied
//! from `elf_bytes`, and `addr_space.heap_start` / `heap_end` are set to
//! the first page after the highest loaded segment.

#![no_std]

use mm::vmm::AddressSpace;
use mm::paging::PageFlags;

/// Errors returned by [`load`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfError {
    /// Input slice is too short to contain a valid ELF header.
    TooShort,
    /// `e_ident[0..4]` is not the ELF magic bytes.
    BadMagic,
    /// Class is not ELFCLASS64 (2).
    NotElf64,
    /// Data encoding is not ELFDATA2LSB (little-endian).
    NotLittleEndian,
    /// `e_type` is not ET_EXEC (2).  Dynamic / relocatable objects are not
    /// supported in Phase 1.
    NotExecutable,
    /// `e_machine` does not match the current compilation target.
    UnsupportedArch,
    /// A program header overflows the slice or contains impossible values.
    BadProgramHeader,
    /// `AddressSpace::map()` failed (OOM or VMA table full).
    MappingFailed,
    /// Arithmetic overflow computing segment extents.
    SegmentOverflow,
}

// ── ELF constants ─────────────────────────────────────────────────────────────

const ELF_MAGIC:     [u8; 4] = [0x7f, b'E', b'L', b'F'];
const ELFCLASS64:    u8      = 2;
const ELFDATA2LSB:   u8      = 1;
const ET_EXEC:       u16     = 2;
const ET_DYN:        u16     = 3;
/// Size of one ELF64 program header.
const PHDR_SIZE:     u16     = 56;
const PT_LOAD:       u32     = 1;
const PT_INTERP:     u32     = 3;

const PF_X: u32 = 1;
const PF_W: u32 = 2;
const _PF_R: u32 = 4; // unused directly; read permission implied

/// Expected `e_machine` value for the current compilation target.
#[cfg(target_arch = "aarch64")]
const EM_TARGET: u16 = 183; // EM_AARCH64
#[cfg(target_arch = "x86_64")]
const EM_TARGET: u16 = 62;  // EM_X86_64
#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
const EM_TARGET: u16 = 0;

// ── Byte-safe field reads (avoids unaligned load UB) ─────────────────────────

#[inline]
fn r16(b: &[u8], off: usize) -> Option<u16> {
    let a: [u8; 2] = b.get(off..off.checked_add(2)?)?.try_into().ok()?;
    Some(u16::from_le_bytes(a))
}

#[inline]
fn r32(b: &[u8], off: usize) -> Option<u32> {
    let a: [u8; 4] = b.get(off..off.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_le_bytes(a))
}

#[inline]
fn r64(b: &[u8], off: usize) -> Option<u64> {
    let a: [u8; 8] = b.get(off..off.checked_add(8)?)?.try_into().ok()?;
    Some(u64::from_le_bytes(a))
}

// ── Parsed ELF header fields ──────────────────────────────────────────────────

#[allow(dead_code)]
struct Ehdr {
    e_type:      u16,
    e_machine:   u16,
    e_entry:     u64,
    e_phoff:     u64,
    e_phentsize: u16,
    e_phnum:     u16,
}

fn parse_ehdr(b: &[u8]) -> Result<Ehdr, ElfError> {
    if b.len() < 64 { return Err(ElfError::TooShort); }
    if b[0..4] != ELF_MAGIC  { return Err(ElfError::BadMagic); }
    if b[4] != ELFCLASS64    { return Err(ElfError::NotElf64); }
    if b[5] != ELFDATA2LSB   { return Err(ElfError::NotLittleEndian); }
    let e_type      = r16(b, 16).ok_or(ElfError::TooShort)?;
    let e_machine   = r16(b, 18).ok_or(ElfError::TooShort)?;
    let e_entry     = r64(b, 24).ok_or(ElfError::TooShort)?;
    let e_phoff     = r64(b, 32).ok_or(ElfError::TooShort)?;
    let e_phentsize = r16(b, 54).ok_or(ElfError::TooShort)?;
    let e_phnum     = r16(b, 56).ok_or(ElfError::TooShort)?;

    if e_type != ET_EXEC && e_type != ET_DYN { return Err(ElfError::NotExecutable); }
    if e_machine != EM_TARGET { return Err(ElfError::UnsupportedArch); }
    // As Linux (load_elf_phdrs): entries of any other size are no ELF64 table.
    if e_phentsize != PHDR_SIZE { return Err(ElfError::BadProgramHeader); }

    Ok(Ehdr { e_type, e_machine, e_entry, e_phoff, e_phentsize, e_phnum })
}

// ── Parsed program header fields ──────────────────────────────────────────────

struct Phdr {
    p_type:   u32,
    p_flags:  u32,
    p_offset: u64,
    p_vaddr:  u64,
    p_filesz: u64,
    p_memsz:  u64,
}

impl Phdr {
    /// Is this PT_LOAD to be mapped? False for an empty one, an error when it
    /// holds more bytes than it has memory for or its extent wraps around.
    fn check_load(&self) -> Result<bool, ElfError> {
        if self.p_filesz > self.p_memsz { return Err(ElfError::BadProgramHeader); }
        if self.p_offset.checked_add(self.p_filesz).is_none() { return Err(ElfError::SegmentOverflow); }
        if self.p_vaddr.checked_add(self.p_memsz).is_none() { return Err(ElfError::SegmentOverflow); }
        Ok(self.p_memsz != 0)
    }
}

fn parse_phdr(b: &[u8], off: usize) -> Result<Phdr, ElfError> {
    Ok(Phdr {
        p_type:   r32(b, off +  0).ok_or(ElfError::BadProgramHeader)?,
        p_flags:  r32(b, off +  4).ok_or(ElfError::BadProgramHeader)?,
        p_offset: r64(b, off +  8).ok_or(ElfError::BadProgramHeader)?,
        p_vaddr:  r64(b, off + 16).ok_or(ElfError::BadProgramHeader)?,
        p_filesz: r64(b, off + 32).ok_or(ElfError::BadProgramHeader)?,
        p_memsz:  r64(b, off + 40).ok_or(ElfError::BadProgramHeader)?,
    })
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Information returned by [`load`] that the kernel needs to build the auxv.
pub struct ElfInfo {
    /// Virtual entry-point address (already includes the load `bias`).
    pub entry:     usize,
    /// Virtual address of the program header table in the loaded image
    /// (already includes the load `bias`).
    pub phdr_va:   usize,
    /// Size in bytes of one program-header entry (`e_phentsize`).
    pub phentsize: usize,
    /// Number of program-header entries (`e_phnum`).
    pub phnum:     usize,
    /// ELF `e_type` (`ET_EXEC` = 2 or `ET_DYN` = 3).  The caller uses this to
    /// pick the load bias and the `AT_BASE`/`AT_ENTRY` auxv values.
    pub e_type:    u16,
    /// If the image carries a `PT_INTERP`, the `(file_offset, length)` of the
    /// interpreter path string within the source bytes (the trailing NUL is
    /// included in the length).  The caller reads the string, loads that
    /// interpreter, and enters at *its* entry point.
    pub interp:    Option<(usize, usize)>,
}

/// Protection of a segment mapped with `flags`. `map_lazy` records read and write; a segment without the write bit must say
/// so, or a store into it is taken for one that may be repeated and faults for ever instead of ending in SIGSEGV.
fn segment_prot(flags: PageFlags) -> u32 {
    mm::vmm::PROT_READ
        | if flags.contains(PageFlags::WRITABLE) { mm::vmm::PROT_WRITE } else { 0 }
        | if flags.contains(PageFlags::EXECUTE) { mm::vmm::PROT_EXEC } else { 0 }
}

/// Load an ELF64 executable from `bytes` into `as_`.
///
/// Maps all `PT_LOAD` segments into `as_` with the correct POSIX protection
/// flags, copies the file-image data into the freshly allocated physical pages,
/// and sets `as_.heap_start` / `heap_end` to the first aligned page after the
/// highest loaded address.
///
/// Returns [`ElfInfo`] on success, which includes the entry-point and the
/// program-header location required to populate `AT_PHDR`, `AT_PHENT`, and
/// `AT_PHNUM` in the process's auxiliary vector.
///
/// # Safety
///
/// `as_` must be a freshly-created `AddressSpace` for the new process.  The
/// function writes to physical memory via identity-mapped kernel addresses, so
/// it must run in kernel mode with interrupts allowed to be off.
pub fn load(bytes: &[u8], as_: &mut AddressSpace, bias: usize) -> Result<ElfInfo, ElfError> {
    let ehdr       = parse_ehdr(bytes)?;
    let phoff      = ehdr.e_phoff     as usize;
    let phentsize  = ehdr.e_phentsize as usize;
    let phnum      = ehdr.e_phnum     as usize;

    // Validate the program-header table fits inside `bytes`.
    let ph_table_end = phoff
        .checked_add(phentsize.checked_mul(phnum).ok_or(ElfError::BadProgramHeader)?)
        .ok_or(ElfError::BadProgramHeader)?;
    if ph_table_end > bytes.len() { return Err(ElfError::BadProgramHeader); }

    let page_size = mm::buddy::PAGE_SIZE;
    let mut highest:   usize = 0;           // highest virtual address loaded (inclusive end)
    let mut load_base: usize = 0;           // base VA = first PT_LOAD's (p_vaddr - p_offset), biased
    let mut first_load = true;
    let mut interp: Option<(usize, usize)> = None;

    for i in 0..phnum {
        let ph_off = phoff + i * phentsize;
        let ph     = parse_phdr(bytes, ph_off)?;

        if ph.p_type == PT_INTERP {
            interp = Some((ph.p_offset as usize, ph.p_filesz as usize));
        }
        if ph.p_type != PT_LOAD || !ph.check_load()? { continue; }

        // ET_DYN images are position-independent: every PT_LOAD is placed at
        // `bias + p_vaddr`.  `bias` is 0 for ET_EXEC, so this collapses to the
        // literal-vaddr behaviour those binaries have always used.
        let vaddr   = (ph.p_vaddr as usize).wrapping_add(bias);
        let memsz   = ph.p_memsz  as usize;
        let filesz  = ph.p_filesz as usize;
        let foffset = ph.p_offset as usize;

        if first_load {
            // load_base is the (biased) virtual address that file offset 0 maps
            // to.  AT_PHDR = load_base + e_phoff.
            load_base = vaddr.wrapping_sub(foffset);
            first_load = false;
        }

        // Validate file data range.
        let fend = foffset.checked_add(filesz).ok_or(ElfError::SegmentOverflow)?;
        if fend > bytes.len() { return Err(ElfError::BadProgramHeader); }

        // Build PageFlags from ELF segment permission bits.
        // W^X enforcement: if both PF_W and PF_X are set, drop the write bit.
        let mut flags = PageFlags::PRESENT | PageFlags::USER;
        if ph.p_flags & PF_W != 0 && ph.p_flags & PF_X == 0 {
            flags |= PageFlags::WRITABLE;
        }
        if ph.p_flags & PF_X != 0 {
            flags |= PageFlags::EXECUTE;
        }
        // PF_R (read permission) is always granted; no separate flag needed.

        // Align the virtual base address down to a page boundary.
        let page_vaddr   = vaddr & !(page_size - 1);
        let page_offset  = vaddr - page_vaddr;          // byte offset into the first page
        let map_size     = memsz.checked_add(page_offset).ok_or(ElfError::SegmentOverflow)?; // total bytes to map

        // Map lazily — avoids requiring one huge contiguous physical allocation
        // (order 15/16 for large MAME-sized segments) that may not be available
        // even with ample RAM due to physical memory fragmentation.
        // BSS pages (memsz > filesz) will be zero-faulted in on first access.
        if !as_.map_lazy(page_vaddr, map_size, flags, false) {
            return Err(ElfError::MappingFailed);
        }
        as_.set_prot(page_vaddr, segment_prot(flags));

        // Fault in and copy the file-image data page by page.
        if filesz > 0 {
            let mut src_off   = foffset;
            let mut dst_va    = vaddr;
            let mut remaining = filesz;

            while remaining > 0 {
                if !as_.handle_user_page_fault(dst_va, false) {
                    return Err(ElfError::MappingFailed);
                }
                let phys     = as_.virt_to_phys(dst_va).ok_or(ElfError::MappingFailed)?;
                let page_off = dst_va & (page_size - 1);
                let chunk    = (page_size - page_off).min(remaining);

                unsafe {
                    core::ptr::copy_nonoverlapping(
                        bytes.as_ptr().add(src_off),
                        mm::phys_to_virt(phys) as *mut u8,
                        chunk,
                    );
                }

                // AArch64: maintain cache coherency for executable pages.
                #[cfg(target_arch = "aarch64")]
                if ph.p_flags & PF_X != 0 {
                    unsafe {
                        let hhdm_addr = mm::phys_to_virt(phys);
                        let end_addr  = hhdm_addr + chunk;
                        let mut addr  = hhdm_addr & !63;
                        while addr < end_addr {
                            core::arch::asm!("dc cvac, {}", in(reg) addr);
                            addr += 64;
                        }
                    }
                }

                dst_va    += chunk;
                src_off   += chunk;
                remaining -= chunk;
            }

            // AArch64: after all pages are copied, invalidate I-cache once.
            #[cfg(target_arch = "aarch64")]
            if ph.p_flags & PF_X != 0 {
                unsafe {
                    // Every CPU: the new image may run anywhere.
                    core::arch::asm!("dsb ish", "ic ialluis", "dsb ish", "isb");
                }
            }
        }

        // Track the highest virtual byte loaded (for heap_start calculation).
        let seg_end = vaddr
            .checked_add(memsz)
            .ok_or(ElfError::SegmentOverflow)?;
        if seg_end > highest { highest = seg_end; }
    }

    // Place the heap just after the highest loaded segment, with a 1-page gap
    // as a guard against accidental underflows.
    if highest > 0 {
        let heap_page = (highest + page_size - 1) & !(page_size - 1);
        as_.heap_start = heap_page + page_size; // guard gap
        as_.heap_end   = as_.heap_start;
    }

    Ok(ElfInfo {
        entry:     (ehdr.e_entry as usize).wrapping_add(bias),
        phdr_va:   load_base.wrapping_add(phoff),
        phentsize: ehdr.e_phentsize as usize,
        phnum:     ehdr.e_phnum     as usize,
        e_type:    ehdr.e_type,
        interp,
    })
}

/// Map an ELF64 executable into `as_` as demand-paged, file-backed VMAs.
///
/// `header` needs to contain only the ELF header and the complete program-
/// header table — no segment data is read here.  Each `PT_LOAD` becomes a
/// lazy VMA backed by the kernel-registered file `file_cap`; the page-fault
/// handler reads pages from the file on first touch and zero-fills anything
/// past `p_filesz` (BSS).  Compared to [`load`], this avoids reading and
/// copying the entire image (hundreds of MB for large binaries) at exec time.
pub fn load_lazy(
    header: &[u8],
    as_: &mut AddressSpace,
    file_cap: usize,
    bias: usize,
) -> Result<ElfInfo, ElfError> {
    let ehdr       = parse_ehdr(header)?;
    let phoff      = ehdr.e_phoff     as usize;
    let phentsize  = ehdr.e_phentsize as usize;
    let phnum      = ehdr.e_phnum     as usize;

    // The whole program-header table must be inside `header`.
    let ph_table_end = phoff
        .checked_add(phentsize.checked_mul(phnum).ok_or(ElfError::BadProgramHeader)?)
        .ok_or(ElfError::BadProgramHeader)?;
    if ph_table_end > header.len() { return Err(ElfError::BadProgramHeader); }

    let page_size = mm::buddy::PAGE_SIZE;
    let mut highest:   usize = 0;
    let mut load_base: usize = 0;
    let mut first_load = true;
    let mut interp: Option<(usize, usize)> = None;

    for i in 0..phnum {
        let ph_off = phoff + i * phentsize;
        let ph     = parse_phdr(header, ph_off)?;

        if ph.p_type == PT_INTERP {
            interp = Some((ph.p_offset as usize, ph.p_filesz as usize));
        }
        if ph.p_type != PT_LOAD || !ph.check_load()? { continue; }

        let vaddr   = (ph.p_vaddr as usize).wrapping_add(bias);
        let memsz   = ph.p_memsz  as usize;
        let filesz  = ph.p_filesz as usize;
        let foffset = ph.p_offset as usize;

        if first_load {
            load_base = vaddr.wrapping_sub(foffset);
            first_load = false;
        }

        // W^X enforcement, as in `load`.
        let mut flags = PageFlags::PRESENT | PageFlags::USER;
        if ph.p_flags & PF_W != 0 && ph.p_flags & PF_X == 0 {
            flags |= PageFlags::WRITABLE;
        }
        if ph.p_flags & PF_X != 0 {
            flags |= PageFlags::EXECUTE;
        }

        let page_vaddr  = vaddr & !(page_size - 1);
        let page_offset = vaddr - page_vaddr;
        let map_size    = memsz.checked_add(page_offset).ok_or(ElfError::SegmentOverflow)?;
        // File offset of the first mapped page.  p_offset ≡ p_vaddr modulo
        // the page size for a loadable segment, so this cannot underflow on
        // a well-formed binary; reject it if it would.
        let file_off = (foffset as u64)
            .checked_sub(page_offset as u64)
            .ok_or(ElfError::BadProgramHeader)?;
        let file_len = filesz.checked_add(page_offset).ok_or(ElfError::SegmentOverflow)? as u64;

        if !as_.map_lazy_file(page_vaddr, map_size, flags, file_cap, file_off, file_len) {
            return Err(ElfError::MappingFailed);
        }

        let seg_end = vaddr
            .checked_add(memsz)
            .ok_or(ElfError::SegmentOverflow)?;
        if seg_end > highest { highest = seg_end; }
    }

    if first_load { return Err(ElfError::BadProgramHeader); } // no PT_LOAD at all

    if highest > 0 {
        let heap_page = (highest + page_size - 1) & !(page_size - 1);
        as_.heap_start = heap_page + page_size; // guard gap
        as_.heap_end   = as_.heap_start;
    }

    Ok(ElfInfo {
        entry:     (ehdr.e_entry as usize).wrapping_add(bias),
        phdr_va:   load_base.wrapping_add(phoff),
        phentsize: ehdr.e_phentsize as usize,
        phnum:     ehdr.e_phnum     as usize,
        e_type:    ehdr.e_type,
        interp,
    })
}

/// True when [`load_lazy_vmo`] can map this image: every non-writable PT_LOAD is page-congruent with its file
/// offset and has no BSS tail (its pages are the file's own); writable segments are copied, whatever they hold.
pub fn lazy_vmo_ok(header: &[u8]) -> bool {
    let Ok(ehdr) = parse_ehdr(header) else { return false };
    let (phoff, phentsize, phnum) = (ehdr.e_phoff as usize, ehdr.e_phentsize as usize, ehdr.e_phnum as usize);
    let Some(end) = phentsize.checked_mul(phnum).and_then(|n| n.checked_add(phoff)) else { return false };
    if end > header.len() { return false; }
    for i in 0..phnum {
        let Ok(ph) = parse_phdr(header, phoff + i * phentsize) else { return false };
        if ph.p_type != PT_LOAD || ph.p_memsz == 0 || ph.p_flags & PF_W != 0 { continue; }
        if ph.p_memsz != ph.p_filesz || ph.p_offset % 4096 != ph.p_vaddr % 4096 { return false; }
    }
    true
}

/// [`load_lazy`] for an image in a tmpfs object `vmo`: non-writable segments are mapped lazily from the object's
/// own pages (nothing read or copied here); writable ones (.data/.bss) are mapped and filled through `read`
/// (file offset, destination), which must copy exactly `dst.len()` bytes. Check [`lazy_vmo_ok`] first.
pub fn load_lazy_vmo(
    header: &[u8],
    as_: &mut AddressSpace,
    vmo: u64,
    bias: usize,
    read: &mut dyn FnMut(usize, &mut [u8]) -> bool,
) -> Result<ElfInfo, ElfError> {
    let ehdr = parse_ehdr(header)?;
    let (phoff, phentsize, phnum) = (ehdr.e_phoff as usize, ehdr.e_phentsize as usize, ehdr.e_phnum as usize);
    let end = phentsize.checked_mul(phnum).and_then(|n| n.checked_add(phoff)).ok_or(ElfError::BadProgramHeader)?;
    if end > header.len() { return Err(ElfError::BadProgramHeader); }
    let page_size = mm::buddy::PAGE_SIZE;
    let (mut highest, mut load_base, mut first_load) = (0usize, 0usize, true);
    let mut interp: Option<(usize, usize)> = None;
    for i in 0..phnum {
        let ph = parse_phdr(header, phoff + i * phentsize)?;
        if ph.p_type == PT_INTERP { interp = Some((ph.p_offset as usize, ph.p_filesz as usize)); }
        if ph.p_type != PT_LOAD || !ph.check_load()? { continue; }
        let vaddr = (ph.p_vaddr as usize).wrapping_add(bias);
        let (memsz, filesz, foffset) = (ph.p_memsz as usize, ph.p_filesz as usize, ph.p_offset as usize);
        if first_load { load_base = vaddr.wrapping_sub(foffset); first_load = false; }
        let mut flags = PageFlags::PRESENT | PageFlags::USER;
        if ph.p_flags & PF_W != 0 && ph.p_flags & PF_X == 0 { flags |= PageFlags::WRITABLE; }
        if ph.p_flags & PF_X != 0 { flags |= PageFlags::EXECUTE; }
        let page_vaddr = vaddr & !(page_size - 1);
        let page_offset = vaddr - page_vaddr;
        let map_size = memsz.checked_add(page_offset).ok_or(ElfError::SegmentOverflow)?;
        if ph.p_flags & PF_W == 0 {
            let file_off = (foffset as u64).checked_sub(page_offset as u64).ok_or(ElfError::BadProgramHeader)?;
            if !as_.map_private_vmo_lazy(page_vaddr, map_size, flags, vmo, file_off) { return Err(ElfError::MappingFailed); }
        } else {
            if !as_.map_lazy(page_vaddr, map_size, flags, false) { return Err(ElfError::MappingFailed); }
            as_.set_prot(page_vaddr, segment_prot(flags));
            let (mut src, mut dst_va, mut remaining) = (foffset, vaddr, filesz);
            while remaining > 0 {
                if !as_.handle_user_page_fault(dst_va, false) { return Err(ElfError::MappingFailed); }
                let phys = as_.virt_to_phys(dst_va).ok_or(ElfError::MappingFailed)?;
                let chunk = (page_size - (dst_va & (page_size - 1))).min(remaining);
                let dst = unsafe { core::slice::from_raw_parts_mut(mm::phys_to_virt(phys) as *mut u8, chunk) };
                if !read(src, dst) { return Err(ElfError::BadProgramHeader); }
                dst_va += chunk; src += chunk; remaining -= chunk;
            }
        }
        let seg_end = vaddr.checked_add(memsz).ok_or(ElfError::SegmentOverflow)?;
        if seg_end > highest { highest = seg_end; }
    }
    if first_load { return Err(ElfError::BadProgramHeader); }
    if highest > 0 {
        let heap_page = (highest + page_size - 1) & !(page_size - 1);
        as_.heap_start = heap_page + page_size;
        as_.heap_end = as_.heap_start;
    }
    Ok(ElfInfo {
        entry: (ehdr.e_entry as usize).wrapping_add(bias),
        phdr_va: load_base.wrapping_add(phoff),
        phentsize: ehdr.e_phentsize as usize,
        phnum: ehdr.e_phnum as usize,
        e_type: ehdr.e_type,
        interp,
    })
}

/// True when every PT_LOAD's file bytes lie inside a file of `size` bytes.
pub fn fits_in(header: &[u8], size: usize) -> bool {
    let Ok(ehdr) = parse_ehdr(header) else { return false };
    let (phoff, phentsize, phnum) = (ehdr.e_phoff as usize, ehdr.e_phentsize as usize, ehdr.e_phnum as usize);
    for i in 0..phnum {
        let Ok(ph) = parse_phdr(header, phoff + i * phentsize) else { return false };
        if ph.p_type != PT_LOAD { continue; }
        match (ph.p_offset as usize).checked_add(ph.p_filesz as usize) { Some(e) if e <= size => {}, _ => return false }
    }
    true
}
