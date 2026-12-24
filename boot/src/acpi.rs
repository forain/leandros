//! Minimal ACPI table parser — extracts the PCI ECAM base from the MCFG table.
//!
//! Walk: RSDP → XSDT → MCFG → first allocation record → BaseAddress.
//! All addresses passed in are *virtual* (HHDM-mapped).

/// RSDP/XSDP signature (without null terminator).
const RSDP_SIG: &[u8; 8] = b"RSD PTR ";

use crate::acpi_a64::{ecam_config_phys, parse_mcfg, segment0_base, segment0_end_bus, EcamRegion, MAX_ECAM};

/// Read a little-endian u32 from a raw byte pointer.
#[inline]
unsafe fn read_u32(p: *const u8) -> u32 {
    u32::from_le_bytes([*p, *p.add(1), *p.add(2), *p.add(3)])
}

/// Read a little-endian u64 from a raw byte pointer.
#[inline]
unsafe fn read_u64(p: *const u8) -> u64 {
    u64::from_le_bytes([
        *p, *p.add(1), *p.add(2), *p.add(3),
        *p.add(4), *p.add(5), *p.add(6), *p.add(7),
    ])
}

/// First valid RSDP in `area` (searched on 16-byte boundaries, as the ACPI
/// spec places it): the 20-byte ACPI 1.0 checksum must be zero, and for
/// revision >= 2 the extended checksum over `Length` (36..=area left) too.
/// Returns its offset in `area`.
pub fn find_rsdp_in(area: &[u8]) -> Option<usize> {
    let sum = |b: &[u8]| b.iter().fold(0u8, |a, &x| a.wrapping_add(x));
    let mut off = 0;
    while off + 20 <= area.len() {
        let r = &area[off..];
        if &r[..8] == RSDP_SIG && sum(&r[..20]) == 0 {
            if r[15] < 2 { return Some(off); }
            if r.len() >= 36 {
                let len = u32::from_le_bytes([r[20], r[21], r[22], r[23]]) as usize;
                if (36..=r.len()).contains(&len) && sum(&r[..len]) == 0 { return Some(off); }
            }
        }
        off += 16;
    }
    None
}

/// Legacy BIOS RSDP search (ACPI 6.5 5.2.5.1), for a boot protocol that
/// passes none (QEMU `-kernel` multiboot1 on SeaBIOS): the first KiB of the
/// EBDA (segment at 0x40E), then the BIOS area 0xE0000-0xFFFFF. Returns the
/// physical address, or 0. Low memory must be mapped at `hhdm_offset`.
///
/// # Safety
/// Physical 0-1 MiB must be readable at `hhdm_offset`.
pub unsafe fn scan_legacy_rsdp(hhdm_offset: u64) -> u64 {
    let at = |phys: usize, len: usize| core::slice::from_raw_parts((phys as u64 + hhdm_offset) as *const u8, len);
    let ebda = (u16::from_le_bytes([at(0x40E, 2)[0], at(0x40E, 2)[1]]) as usize) << 4;
    if (0x8_0000..0xA_0000).contains(&ebda) {
        if let Some(o) = find_rsdp_in(at(ebda, 1024.min(0xA_0000 - ebda))) { return (ebda + o) as u64; }
    }
    match find_rsdp_in(at(0xE_0000, 0x2_0000)) {
        Some(o) => (0xE_0000 + o) as u64,
        None => 0,
    }
}

/// Parse the PCI ECAM base address from ACPI tables.
///
/// # Arguments
/// * `rsdp_phys` — physical address of the RSDP, as reported by the firmware.
/// * `hhdm_offset` — kernel HHDM offset to convert physical → virtual.
///
/// Returns the physical base of the segment-0 MCFG ECAM window (the one
/// starting at bus 0), or 0. Every record is kept for [`mcfg_config_phys`].
///
/// # Safety
/// `rsdp_phys` must be a valid physical address accessible via `rsdp_phys + hhdm_offset`.
pub unsafe fn find_ecam_base(rsdp_phys: u64, hhdm_offset: u64) -> u64 {
    if rsdp_phys == 0 {
        return 0;
    }

    let rsdp = (rsdp_phys + hhdm_offset) as *const u8;

    // Validate RSDP signature.
    if core::slice::from_raw_parts(rsdp, 8) != RSDP_SIG {
        return 0;
    }

    // Prefer XSDT (revision >= 2) over RSDT.
    let revision = *rsdp.add(15);
    let xsdt_phys: u64 = if revision >= 2 {
        read_u64(rsdp.add(24))
    } else {
        // RSDT uses 32-bit pointers; we don't support RSDT-only systems here.
        return 0;
    };

    if xsdt_phys == 0 {
        return 0;
    }

    let xsdt = (xsdt_phys + hhdm_offset) as *const u8;

    // Validate XSDT signature.
    if core::slice::from_raw_parts(xsdt, 4) != b"XSDT" {
        return 0;
    }

    let xsdt_len = read_u32(xsdt.add(4)) as usize;
    if xsdt_len < 36 {
        return 0;
    }

    // Entry array starts at offset 36; each entry is an 8-byte physical pointer.
    let num_entries = (xsdt_len - 36) / 8;
    for i in 0..num_entries {
        let entry_phys = read_u64(xsdt.add(36 + i * 8));
        if entry_phys == 0 {
            continue;
        }

        let table = (entry_phys + hhdm_offset) as *const u8;
        let sig = core::slice::from_raw_parts(table, 4);
        if sig != b"MCFG" {
            continue;
        }

        // Found MCFG: keep every allocation record (segment + bus range).
        let mcfg_len = read_u32(table.add(4)) as usize;
        if !(44..=1 << 20).contains(&mcfg_len) {
            return 0;
        }
        let t = core::slice::from_raw_parts(table, mcfg_len);
        let mut regs = [EcamRegion::default(); MAX_ECAM];
        let n = parse_mcfg(t, &mut regs);
        set_mcfg_regions(&regs[..n]);
        return segment0_base(&regs[..n]);
    }

    0
}

static mut MCFG_REGIONS: [EcamRegion; MAX_ECAM] = [EcamRegion { base: 0, segment: 0, start_bus: 0, end_bus: 0 }; MAX_ECAM];
static MCFG_N: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Record the MCFG allocation records (boot init, before any PCI access that
/// needs them; later calls replace them).
pub fn set_mcfg_regions(r: &[EcamRegion]) {
    let n = r.len().min(MAX_ECAM);
    unsafe {
        let dst = &mut *core::ptr::addr_of_mut!(MCFG_REGIONS);
        dst[..n].copy_from_slice(&r[..n]);
    }
    MCFG_N.store(n, core::sync::atomic::Ordering::Release);
}

/// The recorded MCFG allocation records.
pub fn mcfg_regions() -> &'static [EcamRegion] {
    let n = MCFG_N.load(core::sync::atomic::Ordering::Acquire);
    unsafe { core::slice::from_raw_parts(core::ptr::addr_of!(MCFG_REGIONS) as *const EcamRegion, n) }
}

/// Physical address of a function's ECAM page per MCFG, `None` if no record
/// covers `(segment, bus)`.
pub fn mcfg_config_phys(segment: u16, bus: u8, devfn: u8) -> Option<u64> {
    ecam_config_phys(mcfg_regions(), segment, bus, devfn)
}

/// Segment 0's last bus per ACPI MCFG, once `find_ecam_base` found it.
pub fn mcfg_end_bus() -> Option<u8> {
    segment0_end_bus(mcfg_regions())
}

// ── FADT power-management registers ───────────────────────────────────────────

/// What the kernel needs from the FADT (and the DSDT's `\_S5_` object) to
/// power the machine off and reset it the ACPI way — the same registers
/// Linux's `acpi_enter_sleep_state(ACPI_STATE_S5)` and `acpi_reboot()` use.
/// Port numbers are 0 when the table does not provide that register.
#[derive(Clone, Copy, Debug, Default)]
pub struct AcpiPower {
    /// PM1a/PM1b control blocks (System I/O ports).
    pub pm1a_cnt: u16,
    pub pm1b_cnt: u16,
    /// `\_S5_` SLP_TYPa / SLP_TYPb (3-bit values for PM1x_CNT bits 10..12).
    pub slp_typ_a: u8,
    pub slp_typ_b: u8,
    /// `\_S5_` was found in the DSDT (otherwise the SLP_TYP values are the
    /// QEMU/most-firmware default of 0).
    pub s5_found: bool,
    /// SMI command port and the value that hands the chipset to the OS
    /// (sets SCI_EN), for firmware that boots in legacy mode.
    pub smi_cmd: u16,
    pub acpi_enable: u8,
    /// FADT RESET_REG, when `RESET_REG_SUP` is set and it is in System I/O
    /// space (the only kind this kernel writes): port and value.
    pub reset_port: u16,
    /// PM1a/PM1b event blocks and GPE0 block + length (System I/O).
    pub pm1a_evt: u16,
    pub pm1b_evt: u16,
    pub gpe0: u16,
    pub gpe0_len: u16,
    pub reset_value: u8,
    /// FADT flags: HW_REDUCED_ACPI (no PM1 blocks — arm64 servers).
    pub hw_reduced: bool,
    /// FADT ARM_BOOT_ARCH: PSCI_COMPLIANT / PSCI_USE_HVC (bits 0/1).
    pub arm_boot_arch: u16,
    /// FADT header revision, and IAPC_BOOT_ARCH (offset 109; meaningful from
    /// revision 2): bit 0 LEGACY_DEVICES, bit 1 8042 present, ...
    pub fadt_revision: u8,
    pub iapc_boot_arch: u16,
    /// Sleep-state facts for suspend (kernel pm): FADT LOW_POWER_S0_IDLE_CAPABLE
    /// (flags bit 21: the firmware prefers s2idle over S3), the DSDT's `\_S3_`
    /// SLP_TYP pair, the FACS address (firmware waking vector), and whether
    /// the DSDT names `_PTS` / `_WAK` methods (they need an AML interpreter).
    pub low_power_s0: bool,
    pub s3_found: bool,
    pub s3_typ_a: u8,
    pub s3_typ_b: u8,
    pub facs: u64,
    pub has_pts: bool,
    pub has_wak: bool,
}

const FADT_FLAG_RESET_REG_SUP: u32 = 1 << 10;
const FADT_FLAG_HW_REDUCED:    u32 = 1 << 20;
const FADT_FLAG_LOW_POWER_S0:  u32 = 1 << 21;
const GAS_SYSTEM_IO: u8 = 1;

#[inline]
unsafe fn read_u16(p: *const u8) -> u16 {
    u16::from_le_bytes([*p, *p.add(1)])
}

/// Find a table by signature in the XSDT (or the RSDT for revision-0 RSDPs).
/// Returns its *virtual* address.
pub unsafe fn find_table(rsdp_phys: u64, hhdm_offset: u64, sig: &[u8; 4]) -> Option<*const u8> {
    if rsdp_phys == 0 { return None; }
    let rsdp = (rsdp_phys + hhdm_offset) as *const u8;
    if core::slice::from_raw_parts(rsdp, 8) != RSDP_SIG { return None; }
    let revision = *rsdp.add(15);
    let (root_phys, entry_size, root_sig): (u64, usize, &[u8; 4]) = if revision >= 2 && read_u64(rsdp.add(24)) != 0 {
        (read_u64(rsdp.add(24)), 8, b"XSDT")
    } else {
        (read_u32(rsdp.add(16)) as u64, 4, b"RSDT")
    };
    if root_phys == 0 { return None; }
    let root = (root_phys + hhdm_offset) as *const u8;
    if core::slice::from_raw_parts(root, 4) != root_sig { return None; }
    let len = read_u32(root.add(4)) as usize;
    if len < 36 || len > 1 << 20 { return None; }
    for i in 0..(len - 36) / entry_size {
        let e = root.add(36 + i * entry_size);
        let phys = if entry_size == 8 { read_u64(e) } else { read_u32(e) as u64 };
        if phys == 0 { continue; }
        let t = (phys + hhdm_offset) as *const u8;
        if core::slice::from_raw_parts(t, 4) == sig { return Some(t); }
    }
    None
}

/// Parse the FADT and the DSDT's `\_S5_` package. `None` when there is no
/// usable FADT (no RSDP, or a table that fails its signature check).
///
/// # Safety
/// The ACPI tables must be readable through the HHDM at `hhdm_offset`.
pub unsafe fn find_power_info(rsdp_phys: u64, hhdm_offset: u64) -> Option<AcpiPower> {
    let fadt = find_table(rsdp_phys, hhdm_offset, b"FACP")?;
    let len = read_u32(fadt.add(4)) as usize;
    if len < 116 { return None; }
    let mut p = AcpiPower::default();
    let flags = read_u32(fadt.add(112));
    p.hw_reduced = flags & FADT_FLAG_HW_REDUCED != 0;
    p.low_power_s0 = flags & FADT_FLAG_LOW_POWER_S0 != 0;
    p.facs = read_u32(fadt.add(36)) as u64;
    if len >= 140 && read_u64(fadt.add(132)) != 0 { p.facs = read_u64(fadt.add(132)); }
    p.smi_cmd = read_u32(fadt.add(48)) as u16;
    p.acpi_enable = *fadt.add(52);
    p.pm1a_cnt = read_u32(fadt.add(64)) as u16;
    p.pm1b_cnt = read_u32(fadt.add(68)) as u16;
    if !p.hw_reduced {
        p.pm1a_evt = read_u32(fadt.add(56)) as u16;
        p.pm1b_evt = read_u32(fadt.add(60)) as u16;
        p.gpe0 = read_u32(fadt.add(80)) as u16;
        p.gpe0_len = *fadt.add(92) as u16;
    }
    // ACPI 2.0+ extended blocks win when they are present and in I/O space.
    if len >= 196 {
        if *fadt.add(172) == GAS_SYSTEM_IO && read_u64(fadt.add(176)) != 0 {
            p.pm1a_cnt = read_u64(fadt.add(176)) as u16;
        }
        if *fadt.add(184) == GAS_SYSTEM_IO && read_u64(fadt.add(188)) != 0 {
            p.pm1b_cnt = read_u64(fadt.add(188)) as u16;
        }
    }
    if len >= 129 && flags & FADT_FLAG_RESET_REG_SUP != 0
        && *fadt.add(116) == GAS_SYSTEM_IO && read_u64(fadt.add(120)) != 0 {
        p.reset_port = read_u64(fadt.add(120)) as u16;
        p.reset_value = *fadt.add(128);
    }
    if len >= 131 { p.arm_boot_arch = read_u16(fadt.add(129)); }
    p.fadt_revision = *fadt.add(8);
    if len >= 111 { p.iapc_boot_arch = read_u16(fadt.add(109)); }

    // DSDT: X_DSDT (64-bit) when present, else the 32-bit DSDT field.
    let mut dsdt_phys = read_u32(fadt.add(40)) as u64;
    if len >= 148 && read_u64(fadt.add(140)) != 0 { dsdt_phys = read_u64(fadt.add(140)); }
    if dsdt_phys != 0 {
        let dsdt = (dsdt_phys + hhdm_offset) as *const u8;
        if core::slice::from_raw_parts(dsdt, 4) == b"DSDT" {
            let dlen = read_u32(dsdt.add(4)) as usize;
            if dlen > 36 && dlen < 4 << 20 {
                let aml = core::slice::from_raw_parts(dsdt, dlen);
                if let Some((a, b)) = find_s5(aml) {
                    p.slp_typ_a = a;
                    p.slp_typ_b = b;
                    p.s5_found = true;
                }
                if let Some((a, b)) = find_sx(aml, b"_S3_") {
                    p.s3_typ_a = a;
                    p.s3_typ_b = b;
                    p.s3_found = true;
                }
                p.has_pts = aml.windows(4).any(|w| w == b"_PTS");
                p.has_wak = aml.windows(4).any(|w| w == b"_WAK");
            }
        }
    }
    Some(p)
}

/// Does the AML contain the name segment `name`? A byte search: it may find a match inside other data (a false yes),
/// never miss a name.
pub fn aml_names(aml: &[u8], name: &[u8; 4]) -> bool { aml.windows(4).any(|w| w == name) }

/// Call `f` with the AML of the DSDT and of every SSDT (raw table bytes,
/// header included). For cheap byte-pattern scans, not interpretation.
///
/// True when `f` saw them all. False: a table was left out because its length is not plausible (less than its header, or
/// 4 MiB and more), or the DSDT or the root table was not found; what `f` did not find may still be there.
///
/// # Safety
/// The ACPI tables must be readable through the HHDM at `hhdm_offset`.
pub unsafe fn for_each_aml_table(rsdp_phys: u64, hhdm_offset: u64, f: &mut dyn FnMut(&[u8])) -> bool {
    // None: not a table with this signature. Some(false): one that was left out.
    let mut table = |phys: u64, sig: &[u8; 4]| -> Option<bool> {
        if phys == 0 { return None; }
        let t = (phys + hhdm_offset) as *const u8;
        if core::slice::from_raw_parts(t, 4) != sig { return None; }
        let len = read_u32(t.add(4)) as usize;
        if len == 36 { return Some(true); } // a header alone
        if len < 36 || len >= 4 << 20 { return Some(false); }
        f(core::slice::from_raw_parts(t, len));
        Some(true)
    };
    let mut all = false;
    if let Some(fadt) = find_table(rsdp_phys, hhdm_offset, b"FACP") {
        let len = read_u32(fadt.add(4)) as usize;
        let mut dsdt_phys = if len >= 44 { read_u32(fadt.add(40)) as u64 } else { 0 };
        if len >= 148 && read_u64(fadt.add(140)) != 0 { dsdt_phys = read_u64(fadt.add(140)); }
        all = table(dsdt_phys, b"DSDT") == Some(true);
    }
    if rsdp_phys == 0 { return false; }
    let rsdp = (rsdp_phys + hhdm_offset) as *const u8;
    if core::slice::from_raw_parts(rsdp, 8) != RSDP_SIG { return false; }
    let (root_phys, entry_size) = if *rsdp.add(15) >= 2 && read_u64(rsdp.add(24)) != 0 {
        (read_u64(rsdp.add(24)), 8usize)
    } else {
        (read_u32(rsdp.add(16)) as u64, 4usize)
    };
    if root_phys == 0 { return false; }
    let root = (root_phys + hhdm_offset) as *const u8;
    let len = read_u32(root.add(4)) as usize;
    if len < 36 || len > 1 << 20 { return false; }
    for i in 0..(len - 36) / entry_size {
        let e = root.add(36 + i * entry_size);
        let phys = if entry_size == 8 { read_u64(e) } else { read_u32(e) as u64 };
        if table(phys, b"SSDT") == Some(false) { all = false; }
    }
    all
}

/// Locate `Name(_S5_, Package(){SLP_TYPa, SLP_TYPb, ...})` in raw AML — the
/// standard minimal-OS shortcut that avoids a full AML interpreter. QEMU's
/// DSDT encodes it as `08 5F 53 35 5F 12 06 04 00 00 00 00`.
fn find_s5(aml: &[u8]) -> Option<(u8, u8)> { find_sx(aml, b"_S5_") }

/// `find_s5` for any `\_Sx_` package name.
fn find_sx(aml: &[u8], name: &[u8; 4]) -> Option<(u8, u8)> {
    let mut i = 36;
    while i + 4 < aml.len() {
        if &aml[i..i + 4] == name {
            // Preceded by NameOp (0x08), optionally with a root prefix '\'.
            let named = (i >= 1 && aml[i - 1] == 0x08)
                || (i >= 2 && aml[i - 1] == b'\\' && aml[i - 2] == 0x08);
            let mut j = i + 4;
            if named && j < aml.len() && aml[j] == 0x12 {
                j += 1; // PackageOp
                if j >= aml.len() { return None; }
                let extra = (aml[j] >> 6) as usize; // PkgLength follow bytes
                j += 1 + extra;
                j += 1; // NumElements
                let mut vals = [0u8; 2];
                for v in vals.iter_mut() {
                    if j >= aml.len() { return None; }
                    match aml[j] {
                        0x0A => { // BytePrefix
                            if j + 1 >= aml.len() { return None; }
                            *v = aml[j + 1];
                            j += 2;
                        }
                        0x00 => { *v = 0; j += 1; } // ZeroOp
                        0x01 => { *v = 1; j += 1; } // OneOp
                        b => { *v = b; j += 1; }
                    }
                }
                return Some((vals[0] & 7, vals[1] & 7));
            }
        }
        i += 1;
    }
    None
}

// ── MADT: processor enumeration ───────────────────────────────────────────────

/// One processor-describing MADT entry, as `for_each_madt_cpu` hands it out.
#[derive(Clone, Copy, Debug)]
pub struct MadtCpu {
    /// MADT entry type: [`MADT_LAPIC`], [`MADT_X2APIC`] or [`MADT_GICC`].
    pub kind: u8,
    /// Local APIC ID (Local APIC / x2APIC entries) or `MPIDR_EL1` (GICC).
    pub id: u64,
    /// Flags bit 0: the processor is usable now.
    pub enabled: bool,
    /// "Online Capable" (Local APIC/x2APIC flags bit 1, GICC flags bit 3;
    /// only meaningful with `enabled` clear): the processor may be hot-added
    /// later. Never started by this kernel.
    pub online_capable: bool,
    /// ACPI processor UID: what the PPTT calls the processor.
    pub uid: u32,
}

/// Processor Local APIC (8-bit APIC ID).
pub const MADT_LAPIC:  u8 = 0x00;
/// Processor Local x2APIC (32-bit APIC ID).
pub const MADT_X2APIC: u8 = 0x09;
/// GIC CPU Interface (Arm; carries the MPIDR).
pub const MADT_GICC:   u8 = 0x0B;

/// MADT Interrupt Source Override (an ISA IRQ wired to another GSI and/or
/// with non-ISA polarity/trigger).
pub const MADT_ISO:    u8 = 0x02;

/// Call `f(source_irq, gsi, mps_inti_flags)` for every ISA (bus 0)
/// Interrupt Source Override of the MADT, in table order. Returns `false`
/// when there is no RSDP or no MADT.
///
/// # Safety
/// The ACPI tables must be readable through the HHDM at `hhdm_offset`.
pub unsafe fn for_each_madt_iso(rsdp_phys: u64, hhdm_offset: u64, f: &mut dyn FnMut(u8, u32, u16)) -> bool {
    let Some(madt) = find_table(rsdp_phys, hhdm_offset, b"APIC") else { return false; };
    let len = read_u32(madt.add(4)) as usize;
    if len < 44 || len > 1 << 20 { return false; }
    let mut off = 44;
    while off + 2 <= len {
        let e = madt.add(off);
        let elen = *e.add(1) as usize;
        if elen < 2 || off + elen > len { break; }
        if *e == MADT_ISO && elen >= 10 && *e.add(2) == 0 {
            f(*e.add(3), read_u32(e.add(4)), read_u16(e.add(8)));
        }
        off += elen;
    }
    true
}

/// Call `f` for every processor entry of the MADT (`APIC` signature), in table
/// order. Returns `false` when there is no RSDP or no MADT.
///
/// The same processor may be described by both a Local APIC and a Local
/// x2APIC entry (some firmware lists both for IDs below 255); callers dedupe
/// by ID.
///
/// # Safety
/// The ACPI tables must be readable through the HHDM at `hhdm_offset`.
pub unsafe fn for_each_madt_cpu(rsdp_phys: u64, hhdm_offset: u64, f: &mut dyn FnMut(MadtCpu)) -> bool {
    let Some(madt) = find_table(rsdp_phys, hhdm_offset, b"APIC") else { return false; };
    let len = read_u32(madt.add(4)) as usize;
    if len < 44 || len > 1 << 20 { return false; }
    let mut off = 44; // 36-byte header + local interrupt controller address + flags
    while off + 2 <= len {
        let e = madt.add(off);
        let kind = *e;
        let elen = *e.add(1) as usize;
        if elen < 2 || off + elen > len { break; }
        match kind {
            MADT_LAPIC if elen >= 8 => {
                let flags = read_u32(e.add(4));
                f(MadtCpu { kind, id: *e.add(3) as u64, enabled: flags & 1 != 0, online_capable: flags & 2 != 0, uid: *e.add(2) as u32 });
            }
            MADT_X2APIC if elen >= 16 => {
                let flags = read_u32(e.add(8));
                f(MadtCpu { kind, id: read_u32(e.add(4)) as u64, enabled: flags & 1 != 0, online_capable: flags & 2 != 0, uid: read_u32(e.add(12)) });
            }
            MADT_GICC if elen >= 76 => {
                let flags = read_u32(e.add(12));
                f(MadtCpu { kind, id: read_u64(e.add(68)), enabled: flags & 1 != 0, online_capable: flags & 8 != 0, uid: read_u32(e.add(8)) });
            }
            _ => {}
        }
        off += elen;
    }
    true
}

/// Call `f(signature, virtual address, length)` for every table the XSDT
/// (or RSDT) lists, plus the DSDT the FADT points at (it is not in the
/// root table). Read-only; used by the device inventory (lane lapinv).
///
/// # Safety
/// The ACPI tables must be readable through the HHDM at `hhdm_offset`.
pub unsafe fn for_each_table(rsdp_phys: u64, hhdm_offset: u64, f: &mut dyn FnMut(&[u8; 4], *const u8, usize)) {
    if rsdp_phys == 0 { return; }
    let rsdp = (rsdp_phys + hhdm_offset) as *const u8;
    if core::slice::from_raw_parts(rsdp, 8) != RSDP_SIG { return; }
    let revision = *rsdp.add(15);
    let (root_phys, entry_size, root_sig): (u64, usize, &[u8; 4]) = if revision >= 2 && read_u64(rsdp.add(24)) != 0 {
        (read_u64(rsdp.add(24)), 8, b"XSDT")
    } else {
        (read_u32(rsdp.add(16)) as u64, 4, b"RSDT")
    };
    if root_phys == 0 { return; }
    let root = (root_phys + hhdm_offset) as *const u8;
    if core::slice::from_raw_parts(root, 4) != root_sig { return; }
    let len = read_u32(root.add(4)) as usize;
    if len < 36 || len > 1 << 20 { return; }
    for i in 0..(len - 36) / entry_size {
        let e = root.add(36 + i * entry_size);
        let phys = if entry_size == 8 { read_u64(e) } else { read_u32(e) as u64 };
        if phys == 0 { continue; }
        let t = (phys + hhdm_offset) as *const u8;
        let mut sig = [0u8; 4];
        sig.copy_from_slice(core::slice::from_raw_parts(t, 4));
        let tlen = read_u32(t.add(4)) as usize;
        if tlen < 36 || tlen > 16 << 20 { continue; }
        f(&sig, t, tlen);
        if &sig == b"FACP" && tlen >= 44 {
            let mut dsdt = read_u32(t.add(40)) as u64;
            if tlen >= 148 && read_u64(t.add(140)) != 0 { dsdt = read_u64(t.add(140)); }
            if dsdt != 0 {
                let d = (dsdt + hhdm_offset) as *const u8;
                let dlen = read_u32(d.add(4)) as usize;
                if core::slice::from_raw_parts(d, 4) == b"DSDT" && (36..16 << 20).contains(&dlen) {
                    f(b"DSDT", d, dlen);
                }
            }
        }
    }
}

/// Call `f(iommu_mmio_base, pci_segment)` for every AMD-Vi IOMMU an IVRS
/// table lists: the IVHD blocks (types 0x10, 0x11, 0x40), whose layout is
/// `type, flags, length u16, devid u16, cap offset u16, base u64, segment u16`
/// (Linux drivers/iommu/amd/init.c `init_iommu_all`, `struct ivhd_header`).
/// `ivrs` is the whole table, header included.
pub fn ivrs_for_each_iommu(ivrs: &[u8], f: &mut dyn FnMut(u64, u16)) {
    if ivrs.len() < 48 || &ivrs[0..4] != b"IVRS" { return; }
    let len = (u32::from_le_bytes([ivrs[4], ivrs[5], ivrs[6], ivrs[7]]) as usize).min(ivrs.len());
    let mut off = 48; // 36-byte header + IVinfo (4) + reserved (8)
    while off + 4 <= len {
        let elen = u16::from_le_bytes([ivrs[off + 2], ivrs[off + 3]]) as usize;
        if elen < 4 || off + elen > len { break; }
        if matches!(ivrs[off], 0x10 | 0x11 | 0x40) && elen >= 24 {
            let b = &ivrs[off..];
            let base = u64::from_le_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]);
            f(base, u16::from_le_bytes([b[16], b[17]]));
        }
        off += elen;
    }
}
