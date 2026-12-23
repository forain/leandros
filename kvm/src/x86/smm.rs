//! System management mode: the state save area an SMI writes and RSM reads (AMD APM Vol. 2 10.2.3, table 10-1, revision
//! 0x20064: the AMD64 layout with SMBASE relocation; Linux `struct kvm_smram_state_64`), and the state the handler starts with.
//!
//! The save area is guest memory: what [`load`] returns is checked so far that it describes a CPU state at all.
use super::seg;
use super::vmcb::{VmcbSeg, CR0_PE, CR0_PG, CR4_PAE, EFER_LMA, EFER_LME, EFER_SVME, EFER_VALID};

/// The area starts here from SMBASE on.
pub const AREA: u64 = 0xfe00;
pub const SIZE: usize = 0x200;
/// The handler starts here from SMBASE on.
pub const ENTRY: u64 = 0x8000;
/// SMBASE after power-on.
pub const SMBASE_RESET: u32 = 0x3_0000;
/// Bits 15:0 the layout, bit 17: SMBASE can be moved.
pub const REVISION: u32 = 0x0002_0064;

const CR0_EM: u64 = 1 << 2;
const CR0_TS: u64 = 1 << 3;
/// RFLAGS bits that exist (bit 1 is always set).
const RFLAGS_VALID: u64 = 0x3f_7fd5;

/// What the area holds of the CPU.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct State {
    /// In the order of the instruction encoding: RAX, RCX, RDX, RBX, RSP, RBP, RSI, RDI, R8-R15.
    pub gpr: [u64; 16],
    pub rip: u64,
    pub rflags: u64,
    pub dr6: u64,
    pub dr7: u64,
    pub cr0: u64,
    pub cr3: u64,
    pub cr4: u64,
    /// As the guest sees it, without SVME.
    pub efer: u64,
    /// ES, CS, SS, DS, FS, GS.
    pub seg: [VmcbSeg; 6],
    pub gdtr: VmcbSeg,
    pub ldtr: VmcbSeg,
    pub idtr: VmcbSeg,
    pub tr: VmcbSeg,
    pub cpl: u8,
    pub smbase: u32,
    /// The SMI came right behind STI or MOV SS.
    pub shadow: bool,
}

const O_DESC: usize = 0x00;
const O_NMI_MASK: usize = 0xca;
const O_SHADOW: usize = 0xcb;
const O_EFER: usize = 0xd0;
const O_REVISION: usize = 0xfc;
const O_SMBASE: usize = 0x100;
const O_CR4: usize = 0x148;
const O_CR3: usize = 0x150;
const O_CR0: usize = 0x158;
const O_DR7: usize = 0x160;
const O_DR6: usize = 0x168;
const O_RFLAGS: usize = 0x170;
const O_RIP: usize = 0x178;
/// R15 first, RAX last.
const O_GPR: usize = 0x180;

fn put(b: &mut [u8; SIZE], at: usize, v: u64) { b[at..at + 8].copy_from_slice(&v.to_le_bytes()); }
fn put32(b: &mut [u8; SIZE], at: usize, v: u32) { b[at..at + 4].copy_from_slice(&v.to_le_bytes()); }
fn get(b: &[u8; SIZE], at: usize) -> u64 { let mut v = [0; 8]; v.copy_from_slice(&b[at..at + 8]); u64::from_le_bytes(v) }
fn get32(b: &[u8; SIZE], at: usize) -> u32 { get(b, at) as u32 }

/// The area for `s`. `nmi_masked` is there for the handler to read; RSM goes by what the CPU remembers.
pub fn save(s: &State, nmi_masked: bool) -> [u8; SIZE] {
    let mut b = [0u8; SIZE];
    let mut ss = s.seg[2];
    // The descriptor's DPL is where CPL is kept.
    ss.attrib = (ss.attrib & !(3 << seg::ATTR_DPL_SHIFT)) | ((s.cpl as u16 & 3) << seg::ATTR_DPL_SHIFT);
    for (i, d) in [s.seg[0], s.seg[1], ss, s.seg[3], s.seg[4], s.seg[5], s.gdtr, s.ldtr, s.idtr, s.tr].iter().enumerate() {
        let at = O_DESC + i * 16;
        put32(&mut b, at, d.selector as u32 | (d.attrib as u32) << 16);
        put32(&mut b, at + 4, d.limit);
        put(&mut b, at + 8, d.base);
    }
    b[O_NMI_MASK] = nmi_masked as u8;
    b[O_SHADOW] = s.shadow as u8;
    put32(&mut b, O_REVISION, REVISION);
    put32(&mut b, O_SMBASE, s.smbase);
    for (at, v) in [(O_EFER, s.efer), (O_CR4, s.cr4), (O_CR3, s.cr3), (O_CR0, s.cr0), (O_DR7, s.dr7), (O_DR6, s.dr6), (O_RFLAGS, s.rflags), (O_RIP, s.rip)] {
        put(&mut b, at, v);
    }
    for (i, v) in s.gpr.iter().enumerate() { put(&mut b, O_GPR + (15 - i) * 8, *v); }
    b
}

/// The state RSM goes back to. `None`: no CPU can be in it, which is a shutdown.
pub fn load(b: &[u8; SIZE], maxphys: u8) -> Option<State> {
    let desc = |i: usize| {
        let at = O_DESC + i * 16;
        let w = get32(b, at);
        VmcbSeg { selector: w as u16, attrib: (w >> 16) as u16 & 0xfff, limit: get32(b, at + 4), base: get(b, at + 8) }
    };
    let table = |i: usize| { let d = desc(i); VmcbSeg { selector: 0, attrib: 0, limit: d.limit & 0xffff, base: d.base } };
    let mut s = State {
        gpr: core::array::from_fn(|i| get(b, O_GPR + (15 - i) * 8)),
        rip: get(b, O_RIP), rflags: (get(b, O_RFLAGS) & RFLAGS_VALID) | 2,
        dr6: get(b, O_DR6), dr7: get(b, O_DR7),
        cr0: get(b, O_CR0), cr3: get(b, O_CR3), cr4: get(b, O_CR4), efer: get(b, O_EFER),
        seg: core::array::from_fn(desc), gdtr: table(6), ldtr: desc(7), idtr: table(8), tr: desc(9),
        cpl: 0, smbase: get32(b, O_SMBASE), shadow: b[O_SHADOW] & 1 != 0,
    };
    if (s.cr0 | s.cr4 | s.dr6 | s.dr7) >> 32 != 0 || s.efer & !(EFER_VALID & !EFER_SVME) != 0 { return None; }
    let (pe, pg) = (s.cr0 & CR0_PE != 0, s.cr0 & CR0_PG != 0);
    // Paging needs protection, and "not write-through" needs the cache disabled.
    if (pg && !pe) || (s.cr0 & (1 << 29) != 0 && s.cr0 & (1 << 30) == 0) { return None; }
    s.efer &= !EFER_LMA;
    if s.efer & EFER_LME != 0 && pg {
        let cs = s.seg[1].attrib;
        if s.cr4 & CR4_PAE == 0 || (maxphys < 64 && s.cr3 >> maxphys != 0) || (cs & seg::ATTR_L != 0 && cs & seg::ATTR_DB != 0) { return None; }
        s.efer |= EFER_LMA;
    }
    let long = s.efer & EFER_LMA != 0;
    if !(long && s.seg[1].attrib & seg::ATTR_L != 0) { s.rip &= 0xffff_ffff; }
    s.cpl = if !pe { 0 } else if s.rflags & (1 << 17) != 0 && !long { 3 } else { (s.seg[2].attrib >> seg::ATTR_DPL_SHIFT) as u8 & 3 };
    Some(s)
}

/// The state the handler starts with, coming from `s`: real mode with segments of 4 GiB, interrupts off.
pub fn enter(s: &State) -> State {
    let flat = VmcbSeg { selector: 0, attrib: seg::ATTR_G | seg::ATTR_P | seg::ATTR_S | 3, limit: u32::MAX, base: 0 };
    let mut n = *s;
    n.rflags = 2;
    n.rip = ENTRY;
    n.cr0 &= !(CR0_PE | CR0_EM | CR0_TS | CR0_PG);
    n.cr4 = 0;
    n.efer = 0;
    n.dr7 = 0x400;
    n.idtr = VmcbSeg::default();
    n.seg = [flat; 6];
    n.seg[1] = VmcbSeg { selector: (s.smbase >> 4) as u16, base: s.smbase as u64, ..flat };
    n.cpl = 0;
    n.shadow = false;
    n
}
