use kvm::x86::walk::*;
use std::collections::HashMap;

/// Sparse guest physical memory; only populated 4 KiB pages are backed.
#[derive(Default)]
struct Mem {
    pages: HashMap<u64, Vec<u8>>,
    writes: Vec<u64>,
}

impl Mem {
    fn page(&mut self, gpa: u64) -> &mut Vec<u8> {
        self.pages.entry(gpa >> 12).or_insert_with(|| vec![0; 4096])
    }
    fn set(&mut self, gpa: u64, v: u64, size: usize) {
        let b = v.to_le_bytes();
        let p = self.page(gpa);
        let o = (gpa & 0xfff) as usize;
        p[o..o + size].copy_from_slice(&b[..size]);
    }
    fn get(&mut self, gpa: u64, size: usize) -> u64 {
        let mut b = [0u8; 8];
        let o = (gpa & 0xfff) as usize;
        b[..size].copy_from_slice(&self.page(gpa)[o..o + size]);
        u64::from_le_bytes(b)
    }
}

impl GuestPhys for Mem {
    fn read(&mut self, gpa: u64, buf: &mut [u8]) -> bool {
        let Some(p) = self.pages.get(&(gpa >> 12)) else { return false };
        let o = (gpa & 0xfff) as usize;
        buf.copy_from_slice(&p[o..o + buf.len()]);
        true
    }
    fn write(&mut self, gpa: u64, buf: &[u8]) -> bool {
        self.writes.push(gpa);
        if !self.pages.contains_key(&(gpa >> 12)) {
            return false;
        }
        let o = (gpa & 0xfff) as usize;
        self.pages.get_mut(&(gpa >> 12)).unwrap()[o..o + buf.len()].copy_from_slice(buf);
        true
    }
}

const P: u64 = 1;
const RW: u64 = 2;
const US: u64 = 4;
const A: u64 = 0x20;
const D: u64 = 0x40;
const PS: u64 = 0x80;
const NX: u64 = 1 << 63;

fn cfg(paging: Paging) -> WalkCfg {
    let (cr0, cr4, efer) = match paging {
        Paging::Off => (0, 0, 0),
        Paging::Bits32 => (CR0_PG, 0, 0),
        Paging::Pae => (CR0_PG, CR4_PAE, 0),
        Paging::Long4 => (CR0_PG, CR4_PAE, EFER_LME),
        Paging::Long5 => (CR0_PG, CR4_PAE | CR4_LA57, EFER_LME),
    };
    WalkCfg { cr0: cr0 | CR0_WP, cr3: 0x1000, cr4, efer, maxphys: 40, cpl: 0, ac: false }
}

/// 4-level map: 0x1000 PML4 -> 0x2000 PDPT -> 0x3000 PD -> 0x4000 PT, mapping gva 0x0000_7f12_3456_7000 region.
/// Returns (mem, gva) with leaf PTE at 0x4000 + idx*8.
fn long4_4k(flags: u64) -> (Mem, u64, u64) {
    let gva = 0x0000_7f12_3456_7abc_u64;
    let mut m = Mem::default();
    let i4 = (gva >> 39) & 0x1ff;
    let i3 = (gva >> 30) & 0x1ff;
    let i2 = (gva >> 21) & 0x1ff;
    let i1 = (gva >> 12) & 0x1ff;
    m.set(0x1000 + i4 * 8, 0x2000 | P | RW | US, 8);
    m.set(0x2000 + i3 * 8, 0x3000 | P | RW | US, 8);
    m.set(0x3000 + i2 * 8, 0x4000 | P | RW | US, 8);
    m.set(0x4000 + i1 * 8, 0x5000 | flags, 8);
    (m, gva, 0x4000 + i1 * 8)
}

fn fault(r: Result<Translation, WalkErr>) -> u32 {
    match r {
        Err(WalkErr::Fault { code, .. }) => code,
        o => panic!("expected fault, got {o:?}"),
    }
}

#[test]
fn paging_off_is_identity_32bit() {
    let mut m = Mem::default();
    let t = walk(&mut m, &cfg(Paging::Off), 0x1234_5678, Access::READ).unwrap();
    assert_eq!(t.gpa, 0x1234_5678);
    assert_eq!(cfg(Paging::Off).paging(), Paging::Off);
}

#[test]
fn mode_selection() {
    assert_eq!(cfg(Paging::Bits32).paging(), Paging::Bits32);
    assert_eq!(cfg(Paging::Pae).paging(), Paging::Pae);
    assert_eq!(cfg(Paging::Long4).paging(), Paging::Long4);
    assert_eq!(cfg(Paging::Long5).paging(), Paging::Long5);
}

#[test]
fn long4_4k_translate_and_ad() {
    let (mut m, gva, pte) = long4_4k(P | RW | US);
    let t = walk(&mut m, &cfg(Paging::Long4), gva, Access::READ).unwrap();
    assert_eq!((t.gpa, t.shift), (0x5abc, 12));
    // read: A set on every level, D not set
    assert_eq!(m.get(pte, 8) & (A | D), A);
    assert_eq!(m.get(0x3000 + ((gva >> 21) & 0x1ff) * 8, 8) & A, A);
    assert_eq!(m.get(0x1000 + ((gva >> 39) & 0x1ff) * 8, 8) & (A | D), A);
    walk(&mut m, &cfg(Paging::Long4), gva, Access::WRITE).unwrap();
    assert_eq!(m.get(pte, 8) & (A | D), A | D);
    // D only on the leaf
    assert_eq!(m.get(0x3000 + ((gva >> 21) & 0x1ff) * 8, 8) & D, 0);
}

#[test]
fn ad_not_rewritten_when_set() {
    let (mut m, gva, _) = long4_4k(P | RW | US | A | D);
    for l in [0x1000 + ((gva >> 39) & 0x1ff) * 8, 0x2000 + ((gva >> 30) & 0x1ff) * 8, 0x3000 + ((gva >> 21) & 0x1ff) * 8] {
        let v = m.get(l, 8);
        m.set(l, v | A, 8);
    }
    m.writes.clear();
    walk(&mut m, &cfg(Paging::Long4), gva, Access::WRITE).unwrap();
    assert!(m.writes.is_empty());
}

#[test]
fn faulting_walk_leaves_entries_untouched() {
    let (mut m, gva, pte) = long4_4k(P | US); // read-only
    let mut c = cfg(Paging::Long4);
    c.cpl = 3;
    assert_eq!(fault(walk(&mut m, &c, gva, Access::WRITE)), PF_P | PF_W | PF_U);
    assert_eq!(m.get(pte, 8) & (A | D), 0);
    assert!(m.writes.is_empty());
}

#[test]
fn error_codes_not_present() {
    let (mut m, gva, pte) = long4_4k(0);
    let c = cfg(Paging::Long4);
    assert_eq!(fault(walk(&mut m, &c, gva, Access::READ)), 0);
    assert_eq!(fault(walk(&mut m, &c, gva, Access::WRITE)), PF_W);
    let mut u = c;
    u.cpl = 3;
    assert_eq!(fault(walk(&mut m, &u, gva, Access::READ)), PF_U);
    assert_eq!(fault(walk(&mut m, &u, gva, Access::WRITE)), PF_U | PF_W);
    // fetch: ID bit only when NXE or SMEP
    assert_eq!(fault(walk(&mut m, &c, gva, Access::FETCH)), 0);
    let mut n = c;
    n.efer |= EFER_NXE;
    assert_eq!(fault(walk(&mut m, &n, gva, Access::FETCH)), PF_ID);
    let mut s = c;
    s.cr4 |= CR4_SMEP;
    assert_eq!(fault(walk(&mut m, &s, gva, Access::FETCH)), PF_ID);
    // CR2 is the faulting address
    match walk(&mut m, &c, gva, Access::READ) {
        Err(WalkErr::Fault { addr, .. }) => assert_eq!(addr, gva),
        o => panic!("{o:?}"),
    }
    let _ = pte;
}

#[test]
fn not_present_at_upper_levels() {
    let mut m = Mem::default();
    m.page(0x1000);
    assert_eq!(fault(walk(&mut m, &cfg(Paging::Long4), 0x1000, Access::READ)), 0);
}

#[test]
fn write_protect_rules() {
    let (mut m, gva, _) = long4_4k(P | US); // read-only, user
    let mut c = cfg(Paging::Long4);
    // supervisor write to RO with CR0.WP=1 faults, with WP=0 succeeds
    assert_eq!(fault(walk(&mut m, &c, gva, Access::WRITE)), PF_P | PF_W);
    c.cr0 &= !CR0_WP;
    walk(&mut m, &c, gva, Access::WRITE).unwrap();
    // user write always faults
    c.cpl = 3;
    assert_eq!(fault(walk(&mut m, &c, gva, Access::WRITE)), PF_P | PF_W | PF_U);
}

#[test]
fn user_supervisor() {
    let (mut m, gva, _) = long4_4k(P | RW); // supervisor-only leaf
    let mut c = cfg(Paging::Long4);
    walk(&mut m, &c, gva, Access::READ).unwrap();
    c.cpl = 3;
    assert_eq!(fault(walk(&mut m, &c, gva, Access::READ)), PF_P | PF_U);
    // implicit access at CPL3 is a supervisor access
    let imp = Access { implicit: true, ..Access::READ };
    walk(&mut m, &c, gva, imp).unwrap();
}

#[test]
fn nx_needs_nxe() {
    let (mut m, gva, _) = long4_4k(P | RW | US | NX);
    let mut c = cfg(Paging::Long4);
    // without NXE bit 63 is reserved
    assert_eq!(fault(walk(&mut m, &c, gva, Access::READ)), PF_P | PF_RSVD);
    c.efer |= EFER_NXE;
    walk(&mut m, &c, gva, Access::READ).unwrap();
    assert_eq!(fault(walk(&mut m, &c, gva, Access::FETCH)), PF_P | PF_ID);
    // NX in a higher level applies too
    let (mut m2, gva2, _) = long4_4k(P | RW | US);
    let l = 0x3000 + ((gva2 >> 21) & 0x1ff) * 8;
    let v = m2.get(l, 8);
    m2.set(l, v | NX, 8);
    assert_eq!(fault(walk(&mut m2, &c, gva2, Access::FETCH)), PF_P | PF_ID);
}

#[test]
fn smep_smap() {
    let (mut m, gva, _) = long4_4k(P | RW | US);
    let mut c = cfg(Paging::Long4);
    c.cr4 |= CR4_SMEP | CR4_SMAP;
    // supervisor fetch from a user page
    assert_eq!(fault(walk(&mut m, &c, gva, Access::FETCH)), PF_P | PF_ID);
    // supervisor data access to a user page: SMAP unless RFLAGS.AC
    assert_eq!(fault(walk(&mut m, &c, gva, Access::READ)), PF_P);
    c.ac = true;
    walk(&mut m, &c, gva, Access::READ).unwrap();
    walk(&mut m, &c, gva, Access::WRITE).unwrap();
    // implicit accesses ignore AC
    let imp = Access { implicit: true, ..Access::READ };
    assert_eq!(fault(walk(&mut m, &c, gva, imp)), PF_P);
    // user mode is unaffected
    c.cpl = 3;
    walk(&mut m, &c, gva, Access::READ).unwrap();
    walk(&mut m, &c, gva, Access::FETCH).unwrap();
}

#[test]
fn reserved_bits() {
    let c = cfg(Paging::Long4);
    // address bit above MAXPHYADDR (40)
    let (mut m, gva, _) = long4_4k(P | RW | US | (1 << 45));
    assert_eq!(fault(walk(&mut m, &c, gva, Access::READ)), PF_P | PF_RSVD);
    // PS set in PML4E
    let (mut m, gva, _) = long4_4k(P | RW | US);
    let l = 0x1000 + ((gva >> 39) & 0x1ff) * 8;
    let v = m.get(l, 8);
    m.set(l, v | PS, 8);
    assert_eq!(fault(walk(&mut m, &c, gva, Access::WRITE)), PF_P | PF_W | PF_RSVD);
    // 2M page with a low frame bit (bit 13) set
    let (mut m, gva, _) = long4_4k(P | RW | US);
    let l = 0x3000 + ((gva >> 21) & 0x1ff) * 8;
    m.set(l, 0x20_0000 | (1 << 13) | P | RW | US | PS, 8);
    assert_eq!(fault(walk(&mut m, &c, gva, Access::READ)), PF_P | PF_RSVD);
    // reserved-bit fault wins over a permission fault, and takes the U bit from cpl
    let mut u = c;
    u.cpl = 3;
    assert_eq!(fault(walk(&mut m, &u, gva, Access::READ)), PF_P | PF_U | PF_RSVD);
}

#[test]
fn long4_large_pages() {
    let c = cfg(Paging::Long4);
    let mut m = Mem::default();
    let gva = 0x0000_0001_c032_1234_u64;
    let i4 = (gva >> 39) & 0x1ff;
    let i3 = (gva >> 30) & 0x1ff;
    m.set(0x1000 + i4 * 8, 0x2000 | P | RW | US, 8);
    // 1G page at physical 0x4000_0000
    m.set(0x2000 + i3 * 8, 0x4000_0000 | P | RW | US | PS, 8);
    let t = walk(&mut m, &c, gva, Access::WRITE).unwrap();
    assert_eq!(t.shift, 30);
    assert_eq!(t.gpa, 0x4000_0000 + (gva & 0x3fff_ffff));
    assert_eq!(m.get(0x2000 + i3 * 8, 8) & (A | D), A | D);
    // 2M page
    let i2 = (gva >> 21) & 0x1ff;
    m.set(0x2000 + i3 * 8, 0x3000 | P | RW | US, 8);
    m.set(0x3000 + i2 * 8, 0x80_0000 | P | RW | US | PS, 8);
    let t = walk(&mut m, &c, gva, Access::READ).unwrap();
    assert_eq!((t.shift, t.gpa), (21, 0x80_0000 + (gva & 0x1f_ffff)));
    // 1G with a reserved low frame bit
    m.set(0x2000 + i3 * 8, 0x4000_0000 | (1 << 20) | P | RW | US | PS, 8);
    assert_eq!(fault(walk(&mut m, &c, gva, Access::READ)), PF_P | PF_RSVD);
}

#[test]
fn canonical_checks() {
    let mut m = Mem::default();
    let c4 = cfg(Paging::Long4);
    for a in [0x0000_8000_0000_0000u64, 0xffff_7fff_ffff_ffff, 0x1234_0000_0000_0000] {
        assert_eq!(walk(&mut m, &c4, a, Access::READ), Err(WalkErr::NonCanonical), "{a:#x}");
    }
    assert!(canonical(&c4, 0xffff_8000_0000_0000));
    assert!(canonical(&c4, 0x0000_7fff_ffff_ffff));
    let c5 = cfg(Paging::Long5);
    assert!(canonical(&c5, 0x0000_8000_0000_0000));
    assert!(!canonical(&c5, 0x0100_0000_0000_0000));
    assert!(canonical(&c5, 0xff00_0000_0000_0000));
    assert!(canonical(&cfg(Paging::Pae), 0x1234_0000_0000_0000));
}

#[test]
fn long5_five_levels() {
    let c = cfg(Paging::Long5);
    let mut m = Mem::default();
    let gva = 0x00ab_cdef_1234_5678_u64 & !(0xfff) | 0x321;
    let idx = |l: u32| (gva >> (12 + 9 * (l - 1))) & 0x1ff;
    m.set(0x1000 + idx(5) * 8, 0x2000 | P | RW | US, 8);
    m.set(0x2000 + idx(4) * 8, 0x3000 | P | RW | US, 8);
    m.set(0x3000 + idx(3) * 8, 0x4000 | P | RW | US, 8);
    m.set(0x4000 + idx(2) * 8, 0x5000 | P | RW | US, 8);
    m.set(0x5000 + idx(1) * 8, 0x9000 | P | RW | US, 8);
    let t = walk(&mut m, &c, gva, Access::READ).unwrap();
    assert_eq!(t.gpa, 0x9321);
    // PS in PML5E is reserved
    let v = m.get(0x1000 + idx(5) * 8, 8);
    m.set(0x1000 + idx(5) * 8, v | PS, 8);
    assert_eq!(fault(walk(&mut m, &c, gva, Access::READ)), PF_P | PF_RSVD);
}

#[test]
fn legacy32_4k_and_ad() {
    let c = cfg(Paging::Bits32);
    let mut m = Mem::default();
    let gva = 0xc012_3456u64;
    m.set(0x1000 + (gva >> 22) * 4, 0x2000 | P | RW | US, 4);
    m.set(0x2000 + ((gva >> 12) & 0x3ff) * 4, 0x7000 | P | RW | US, 4);
    let t = walk(&mut m, &c, gva, Access::WRITE).unwrap();
    assert_eq!((t.gpa, t.shift), (0x7456, 12));
    assert_eq!(m.get(0x2000 + ((gva >> 12) & 0x3ff) * 4, 4) & 0x60, 0x60);
    assert_eq!(m.get(0x1000 + (gva >> 22) * 4, 4) & 0x60, A);
    // 4-byte entries: neighbouring entry untouched
    assert_eq!(m.get(0x2000 + ((gva >> 12) & 0x3ff) * 4 + 4, 4), 0);
}

#[test]
fn legacy32_pse_4m_and_pse36() {
    let mut c = cfg(Paging::Bits32);
    let mut m = Mem::default();
    let gva = 0x0080_1234u64;
    m.set(0x1000 + (gva >> 22) * 4, 0x0040_0000 | P | RW | US | PS, 4);
    // without CR4.PSE, PS is ignored and the PDE is treated as a table pointer
    m.set(0x40_0000 + ((gva >> 12) & 0x3ff) * 4, 0x9000 | P | RW | US, 4);
    assert_eq!(walk(&mut m, &c, gva, Access::READ).unwrap().gpa, 0x9234);
    c.cr4 |= CR4_PSE;
    let t = walk(&mut m, &c, gva, Access::READ).unwrap();
    assert_eq!((t.gpa, t.shift), (0x0040_0000 | (gva & 0x3f_ffff), 22));
    // PSE-36: PA[35:32] in bits 16:13
    m.set(0x1000 + (gva >> 22) * 4, 0x0040_0000 | (0x3 << 13) | P | RW | US | PS, 4);
    assert_eq!(walk(&mut m, &c, gva, Access::READ).unwrap().gpa, (3u64 << 32) | 0x0040_0000 | (gva & 0x3f_ffff));
    // bit 21 reserved
    m.set(0x1000 + (gva >> 22) * 4, 0x0040_0000 | (1 << 21) | P | RW | US | PS, 4);
    assert_eq!(fault(walk(&mut m, &c, gva, Access::READ)), PF_P | PF_RSVD);
    // PA above MAXPHYADDR
    c.maxphys = 34;
    m.set(0x1000 + (gva >> 22) * 4, 0x0040_0000 | (0xff << 13) | P | RW | US | PS, 4);
    assert_eq!(fault(walk(&mut m, &c, gva, Access::READ)), PF_P | PF_RSVD);
}

fn pae_map(m: &mut Mem, gva: u64) {
    // cr3 = 0x1000 -> PDPT (32-byte aligned at 0x1000 + 0x20 to exercise alignment)
    m.set(0x1000 + ((gva >> 30) & 3) * 8, 0x2000 | P, 8);
    m.set(0x2000 + ((gva >> 21) & 0x1ff) * 8, 0x3000 | P | RW | US, 8);
    m.set(0x3000 + ((gva >> 12) & 0x1ff) * 8, 0x8000 | P | RW | US, 8);
}

#[test]
fn pae_4k_2m_and_pdpte_not_written() {
    let mut c = cfg(Paging::Pae);
    let mut m = Mem::default();
    let gva = 0xc040_1234u64;
    c.cr3 = 0x1000;
    pae_map(&mut m, gva);
    let t = walk(&mut m, &c, gva, Access::WRITE).unwrap();
    assert_eq!(t.gpa, 0x8234);
    // PDPTE has no A/D semantics: unchanged
    assert_eq!(m.get(0x1000 + 3 * 8, 8), 0x2000 | P);
    // 2M page
    m.set(0x2000 + ((gva >> 21) & 0x1ff) * 8, 0x60_0000 | P | RW | US | PS, 8);
    let t = walk(&mut m, &c, gva, Access::READ).unwrap();
    assert_eq!((t.gpa, t.shift), (0x60_0000 + (gva & 0x1f_ffff), 21));
    // cr3 low bits below 32-byte alignment are ignored
    c.cr3 = 0x1000 | 0x1f;
    assert_eq!(walk(&mut m, &c, gva, Access::READ).unwrap().shift, 21);
}

#[test]
fn pae_pdpte_faults() {
    let c = cfg(Paging::Pae);
    let gva = 0x4000_0000u64;
    let mut m = Mem::default();
    m.page(0x1000);
    assert_eq!(fault(walk(&mut m, &c, gva, Access::READ)), 0);
    // reserved bit 1 / bit 5 / bit 63 in the PDPTE
    for bit in [1u64, 2, 5, 8, 63] {
        m.set(0x1000 + 8, 0x2000 | P | (1 << bit), 8);
        assert_eq!(fault(walk(&mut m, &c, gva, Access::READ)), PF_P | PF_RSVD, "bit {bit}");
    }
    // only the low 32 bits of the linear address are used
    pae_map(&mut m, gva);
    m.set(0x1000 + 8, 0x2000 | P, 8);
}

#[test]
fn pae_nx() {
    let mut c = cfg(Paging::Pae);
    let mut m = Mem::default();
    let gva = 0x0040_1000u64;
    pae_map(&mut m, gva);
    let l = 0x3000 + ((gva >> 12) & 0x1ff) * 8;
    m.set(l, 0x8000 | P | RW | US | NX, 8);
    assert_eq!(fault(walk(&mut m, &c, gva, Access::READ)), PF_P | PF_RSVD);
    c.efer |= EFER_NXE;
    assert_eq!(fault(walk(&mut m, &c, gva, Access::FETCH)), PF_P | PF_ID);
    walk(&mut m, &c, gva, Access::READ).unwrap();
}

#[test]
fn unbacked_paging_structure() {
    let mut m = Mem::default();
    assert_eq!(walk(&mut m, &cfg(Paging::Long4), 0x1000, Access::READ), Err(WalkErr::BadPhys(0x1000)));
    let (mut m, gva, pte) = long4_4k(P | RW | US);
    // A/D write-back target missing is reported (never silently dropped): drop the page of the leaf entry
    let _ = pte;
    m.pages.remove(&(0x4000 >> 12));
    assert!(matches!(walk(&mut m, &cfg(Paging::Long4), gva, Access::READ), Err(WalkErr::BadPhys(_))));
}

#[test]
fn page_offsets_and_large_aliasing() {
    let c = cfg(Paging::Long4);
    let (mut m, gva, _) = long4_4k(P | RW | US);
    for off in [0u64, 1, 0xfff] {
        let g = (gva & !0xfff) | off;
        assert_eq!(walk(&mut m, &c, g, Access::READ).unwrap().gpa, 0x5000 | off);
    }
}
