//! Guest page-table walker (Intel SDM Vol. 3 ch. 4 / AMD APM Vol. 2 ch. 5): linear -> guest-physical for every
//! paging mode (off, 32-bit, PAE, 4-level, 5-level), with the permission checks (U/S, R/W, NX, CR0.WP, SMEP, SMAP),
//! reserved-bit checks, accessed/dirty updates and the #PF error codes. Needed under nesting because DecodeAssists is
//! not exposed, so the emulator fetches instruction bytes through this walker. Memory-protection keys are not modelled
//! (PK error-code bit never set). Pure: guest-physical memory is reached only through [`GuestPhys`].

pub const CR0_PG: u64 = 1 << 31;
pub const CR0_WP: u64 = 1 << 16;
pub const CR4_PSE: u64 = 1 << 4;
pub const CR4_PAE: u64 = 1 << 5;
pub const CR4_SMEP: u64 = 1 << 20;
pub const CR4_SMAP: u64 = 1 << 21;
pub const CR4_LA57: u64 = 1 << 12;
pub const EFER_LME: u64 = 1 << 8;
pub const EFER_NXE: u64 = 1 << 11;

pub const PF_P: u32 = 1;
pub const PF_W: u32 = 2;
pub const PF_U: u32 = 4;
pub const PF_RSVD: u32 = 8;
pub const PF_ID: u32 = 16;

const E_P: u64 = 1;
const E_RW: u64 = 1 << 1;
const E_US: u64 = 1 << 2;
const E_A: u64 = 1 << 5;
const E_D: u64 = 1 << 6;
const E_PS: u64 = 1 << 7;
const E_NX: u64 = 1 << 63;
const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;

/// Guest-physical memory as the walker sees it. `false` = the address is not backed (the caller turns that into an
/// NPF / MMIO decision).
pub trait GuestPhys {
    fn read(&mut self, gpa: u64, buf: &mut [u8]) -> bool;
    fn write(&mut self, gpa: u64, buf: &[u8]) -> bool;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Paging {
    Off,
    Bits32,
    Pae,
    Long4,
    Long5,
}

/// Control state the walk depends on.
#[derive(Clone, Copy, Debug)]
pub struct WalkCfg {
    pub cr0: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub efer: u64,
    /// Guest MAXPHYADDR (CPUID 0x80000008 EAX[7:0]); entry bits `maxphys..=51` are reserved.
    pub maxphys: u8,
    pub cpl: u8,
    /// RFLAGS.AC (SMAP override for explicit supervisor accesses).
    pub ac: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Access {
    pub write: bool,
    pub fetch: bool,
    /// Implicit supervisor access (descriptor-table / TSS): always supervisor, SMAP applies regardless of AC.
    pub implicit: bool,
}

impl Access {
    pub const READ: Access = Access { write: false, fetch: false, implicit: false };
    pub const WRITE: Access = Access { write: true, fetch: false, implicit: false };
    pub const FETCH: Access = Access { write: false, fetch: true, implicit: false };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Translation {
    pub gpa: u64,
    /// log2 of the page size the leaf mapped (12, 21, 22, 30).
    pub shift: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WalkErr {
    /// #PF with this error code at `addr` (CR2).
    Fault { addr: u64, code: u32 },
    /// Long mode non-canonical address: #GP(0) (#SS(0) for stack accesses), not a #PF.
    NonCanonical,
    /// A paging structure sits at a guest-physical address that is not backed.
    BadPhys(u64),
}

impl WalkCfg {
    pub fn paging(&self) -> Paging {
        if self.cr0 & CR0_PG == 0 {
            Paging::Off
        } else if self.efer & EFER_LME != 0 {
            if self.cr4 & CR4_LA57 != 0 {
                Paging::Long5
            } else {
                Paging::Long4
            }
        } else if self.cr4 & CR4_PAE != 0 {
            Paging::Pae
        } else {
            Paging::Bits32
        }
    }
    fn nxe(&self) -> bool {
        self.efer & EFER_NXE != 0
    }
    fn rsvd_mask(&self) -> u64 {
        // bits maxphys..=51, plus bit 63 without EFER.NXE
        let mp = self.maxphys.clamp(32, 52) as u32;
        let hi = (ADDR_MASK | 0xfff) & !((1u64 << mp) - 1);
        hi | if self.nxe() { 0 } else { E_NX }
    }
}

/// Is `a` canonical for the paging mode (always true outside long mode).
pub fn canonical(cfg: &WalkCfg, a: u64) -> bool {
    match cfg.paging() {
        Paging::Long4 => ((a as i64) << 16 >> 16) as u64 == a,
        Paging::Long5 => ((a as i64) << 7 >> 7) as u64 == a,
        _ => true,
    }
}

struct Ent {
    gpa: u64,
    val: u64,
    size: usize,
}

fn rd(mem: &mut dyn GuestPhys, gpa: u64, size: usize) -> Result<u64, WalkErr> {
    let mut b = [0u8; 8];
    if !mem.read(gpa, &mut b[..size]) {
        return Err(WalkErr::BadPhys(gpa));
    }
    Ok(u64::from_le_bytes(b))
}

/// Translate `gva`. On success the accessed (and, for writes, dirty) bits are set in the guest's paging structures.
pub fn walk(mem: &mut dyn GuestPhys, cfg: &WalkCfg, gva: u64, acc: Access) -> Result<Translation, WalkErr> {
    let mode = cfg.paging();
    if mode == Paging::Off {
        return Ok(Translation { gpa: gva & 0xffff_ffff, shift: 12 });
    }
    if !canonical(cfg, gva) {
        return Err(WalkErr::NonCanonical);
    }
    let user_acc = cfg.cpl == 3 && !acc.implicit;
    let mut code = if user_acc { PF_U } else { 0 };
    if acc.write {
        code |= PF_W;
    }
    if acc.fetch && (cfg.nxe() || cfg.cr4 & CR4_SMEP != 0) {
        code |= PF_ID;
    }
    let np = WalkErr::Fault { addr: gva, code };
    let prot = WalkErr::Fault { addr: gva, code: code | PF_P };
    let rsvd = WalkErr::Fault { addr: gva, code: code | PF_P | PF_RSVD };

    let mut ents: [Option<Ent>; 5] = [const { None }; 5];
    let mut n = 0;
    let (mut eff_w, mut eff_u, mut eff_nx) = (true, true, false);
    let leaf_gpa;
    let shift;
    let leaf_val;
    let rmask = cfg.rsvd_mask();

    if mode == Paging::Bits32 {
        let gva = gva & 0xffff_ffff;
        let pde_gpa = (cfg.cr3 & 0xffff_f000) + ((gva >> 22) & 0x3ff) * 4;
        let pde = rd(mem, pde_gpa, 4)?;
        if pde & E_P == 0 {
            return Err(np);
        }
        ents[n] = Some(Ent { gpa: pde_gpa, val: pde, size: 4 });
        n += 1;
        eff_w &= pde & E_RW != 0;
        eff_u &= pde & E_US != 0;
        if pde & E_PS != 0 && cfg.cr4 & CR4_PSE != 0 {
            // 4 MiB page, PSE-36: bits 20:13 = PA[39:32], bit 21 reserved.
            let pa = (pde & 0xffc0_0000) | (((pde >> 13) & 0xff) << 32);
            if pde & (1 << 21) != 0 || pa >> cfg.maxphys.clamp(32, 52) != 0 {
                return Err(rsvd);
            }
            leaf_gpa = pa | (gva & 0x3f_ffff);
            shift = 22;
            leaf_val = pde;
        } else {
            let pte_gpa = (pde & 0xffff_f000) + ((gva >> 12) & 0x3ff) * 4;
            let pte = rd(mem, pte_gpa, 4)?;
            if pte & E_P == 0 {
                return Err(np);
            }
            ents[n] = Some(Ent { gpa: pte_gpa, val: pte, size: 4 });
            n += 1;
            eff_w &= pte & E_RW != 0;
            eff_u &= pte & E_US != 0;
            leaf_gpa = (pte & 0xffff_f000) | (gva & 0xfff);
            shift = 12;
            leaf_val = pte;
        }
    } else {
        // PAE / long mode: 8-byte entries, 9 bits per level.
        let (mut lvl, mut table) = match mode {
            Paging::Pae => {
                let gva32 = gva & 0xffff_ffff;
                let gpa = (cfg.cr3 & 0xffff_ffe0) + ((gva32 >> 30) & 3) * 8;
                let pdpte = rd(mem, gpa, 8)?;
                if pdpte & E_P == 0 {
                    return Err(np);
                }
                // PDPTE: bits 1,2 and 5..8 reserved, plus the address-width/NX bits. Not written back (cached by HW).
                let bad = (pdpte & 0x1e6) != 0 || pdpte & (rmask | E_NX) != 0;
                if bad {
                    return Err(rsvd);
                }
                (2u32, pdpte & ADDR_MASK)
            }
            Paging::Long5 => (5, cfg.cr3 & ADDR_MASK),
            _ => (4, cfg.cr3 & ADDR_MASK),
        };
        let gva = if mode == Paging::Pae { gva & 0xffff_ffff } else { gva };
        loop {
            let idx = (gva >> (12 + 9 * (lvl - 1))) & 0x1ff;
            let egpa = table + idx * 8;
            let e = rd(mem, egpa, 8)?;
            if e & E_P == 0 {
                return Err(np);
            }
            if e & rmask != 0 {
                return Err(rsvd);
            }
            let ps = e & E_PS != 0;
            // PS is reserved in PML5E/PML4E; 1G pages exist only in long mode.
            if ps && (lvl >= 4 || (lvl == 3 && mode == Paging::Pae)) {
                return Err(rsvd);
            }
            let large = lvl <= 3 && ps;
            if large {
                // reserved low address bits of the big-page frame
                let low = match lvl {
                    3 => 0x3fff_e000u64, // bits 29:13
                    _ => 0x001f_e000,    // bits 20:13
                };
                if e & low != 0 {
                    return Err(rsvd);
                }
            }
            ents[n] = Some(Ent { gpa: egpa, val: e, size: 8 });
            n += 1;
            eff_w &= e & E_RW != 0;
            eff_u &= e & E_US != 0;
            eff_nx |= e & E_NX != 0;
            if large || lvl == 1 {
                shift = 12 + 9 * (lvl as u8 - 1);
                let m = (1u64 << shift) - 1;
                leaf_gpa = (e & ADDR_MASK & !m) | (gva & m);
                leaf_val = e;
                break;
            }
            table = e & ADDR_MASK;
            lvl -= 1;
        }
    }

    // Permission checks (leaf-effective rights).
    let smep = cfg.cr4 & CR4_SMEP != 0;
    let smap = cfg.cr4 & CR4_SMAP != 0;
    let wp = cfg.cr0 & CR0_WP != 0;
    if user_acc && !eff_u {
        return Err(prot);
    }
    if acc.fetch && cfg.nxe() && eff_nx {
        return Err(prot);
    }
    if acc.write && !eff_w && (user_acc || wp) {
        return Err(prot);
    }
    if !user_acc && eff_u {
        if acc.fetch && smep {
            return Err(prot);
        }
        if !acc.fetch && smap && (acc.implicit || !cfg.ac) {
            return Err(prot);
        }
    }

    // Accessed / dirty: A on every entry used, D on the leaf of a write.
    let last = n - 1;
    for (i, e) in ents.iter().enumerate().take(n) {
        let e = e.as_ref().unwrap();
        let mut v = e.val | E_A;
        if i == last && acc.write {
            v |= E_D;
        }
        if v != e.val {
            let b = v.to_le_bytes();
            if !mem.write(e.gpa, &b[..e.size]) {
                return Err(WalkErr::BadPhys(e.gpa));
            }
        }
    }
    let _ = leaf_val;
    Ok(Translation { gpa: leaf_gpa, shift })
}
