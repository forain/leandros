//! Minimal x86 instruction emulator for MMIO / string-PIO exits (svm.md D4). Table-free decoder for exactly:
//! MOV 88/89/8A/8B/C6/C7/A0-A3, MOVZX 0F B6/B7, MOVSX 0F BE/BF, MOVSXD 63, MOVS A4/A5, STOS AA/AB, INS 6C/6D,
//! OUTS 6E/6F (all with REP), and the flag-only compares CMP 38-3B / 80,81,83 /7 and TEST 84/85 / F6,F7 /0 (r/m forms:
//! RFLAGS CF PF AF ZF SF OF are computed, nothing is written back; the guests' MMIO accesses do `test [mem], imm`), and
//! ADD OR ADC SBB AND SUB XOR with a memory operand (00-33, 80,81,83 /0-6; LOCK allowed on the store forms: a device
//! register sees one read and one write, as with Linux). All legacy prefixes, REX, 16/32/64-bit modes, 16/32/64-bit addressing, RIP-relative.
//! Anything else decodes to [`DecErr::Unsupported`] (the caller logs the bytes and injects #UD / fails the exit).
//!
//! Pure. Memory goes through [`Env`], which translates and classifies (RAM vs MMIO). An access that must leave the
//! kernel (MMIO, port) comes back as [`Outcome::Io`]; the caller performs it and calls [`Emul::resume`] with the read
//! data (ignored for writes). Source: Intel SDM Vol. 2 / AMD APM Vol. 3 opcode maps. Outside 64-bit mode every access is
//! checked against the limit and the type of its segment: the CPU has done that at most for the access that made it exit, not
//! for the other operand or for the next iterations of a REP.
use super::seg;
use super::walk::{self, Access, GuestPhys, WalkCfg, WalkErr};

pub const ES: usize = 0;
pub const CS: usize = 1;
pub const SS: usize = 2;
pub const DS: usize = 3;
pub const FS: usize = 4;
pub const GS: usize = 5;

pub const RAX: usize = 0;
pub const RCX: usize = 1;
pub const RDX: usize = 2;
pub const RBX: usize = 3;
pub const RSP: usize = 4;
pub const RBP: usize = 5;
pub const RSI: usize = 6;
pub const RDI: usize = 7;

pub const RFLAGS_CF: u64 = 1;
pub const RFLAGS_PF: u64 = 1 << 2;
pub const RFLAGS_AF: u64 = 1 << 4;
pub const RFLAGS_ZF: u64 = 1 << 6;
pub const RFLAGS_SF: u64 = 1 << 7;
pub const RFLAGS_DF: u64 = 1 << 10;
pub const RFLAGS_OF: u64 = 1 << 11;
/// The six arithmetic status flags.
pub const RFLAGS_ARITH: u64 = RFLAGS_CF | RFLAGS_PF | RFLAGS_AF | RFLAGS_ZF | RFLAGS_SF | RFLAGS_OF;
/// Iterations of one REP string op per [`Emul::run`] before it yields [`Outcome::Restart`].
pub const REP_BATCH: u32 = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuMode {
    Real,
    /// Protected mode, CS.D=0 (also virtual-8086 callers use Real).
    Prot16,
    /// Protected / compatibility mode, CS.D=1.
    Prot32,
    /// 64-bit mode (CS.L=1).
    Long,
}

/// Limit (in bytes, granularity applied) and attributes of a segment, as in the VMCB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegLimit {
    pub limit: u32,
    pub attr: u16,
}

impl SegLimit {
    /// Flat, writable, 32 bits.
    pub const FLAT: SegLimit = SegLimit { limit: u32::MAX, attr: seg::ATTR_P | seg::ATTR_S | seg::ATTR_DB | seg::ATTR_G | 3 };

    /// May `size` bytes at offset `ea` be read or written? `prot`: a code segment is not writable (in real mode it is).
    fn allows(&self, ea: u64, size: u8, write: bool, prot: bool) -> bool {
        let (code, down, rw) = (self.attr & 8 != 0, self.attr & 4 != 0, self.attr & 2 != 0);
        if self.attr & seg::ATTR_P == 0 { return false; }
        let denied = if write { !rw || (code && prot) } else { code && !rw };
        if denied { return false; }
        let last = ea + size.max(1) as u64 - 1;
        if !code && down {
            // Expand-down: the valid offsets are above the limit.
            ea > self.limit as u64 && last <= if self.attr & seg::ATTR_DB != 0 { 0xffff_ffff } else { 0xffff }
        } else {
            last <= self.limit as u64
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Regs {
    pub gpr: [u64; 16],
    pub rip: u64,
    pub rflags: u64,
    /// Segment bases indexed ES, CS, SS, DS, FS, GS.
    pub seg_base: [u64; 6],
    /// In the same order. Not looked at in 64-bit mode.
    pub seg: [SegLimit; 6],
    pub mode: CpuMode,
    pub la57: bool,
}

impl Regs {
    pub fn new(mode: CpuMode) -> Regs {
        Regs { gpr: [0; 16], rip: 0, rflags: 2, seg_base: [0; 6], seg: [SegLimit::FLAT; 6], mode, la57: false }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecErr {
    /// The byte window ended mid-instruction (and is shorter than 15 bytes): fetch more.
    NeedMore,
    /// Longer than 15 bytes (#GP) or an invalid prefix/encoding combination (#UD).
    Invalid,
    /// A valid instruction outside the D4 set.
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exc {
    pub vector: u8,
    pub has_err: bool,
    pub err: u32,
    /// CR2 for #PF.
    pub cr2: u64,
}

impl Exc {
    pub const fn gp0() -> Exc {
        Exc { vector: 13, has_err: true, err: 0, cr2: 0 }
    }
    pub const fn ss0() -> Exc {
        Exc { vector: 12, has_err: true, err: 0, cr2: 0 }
    }
    pub const fn ud() -> Exc {
        Exc { vector: 6, has_err: false, err: 0, cr2: 0 }
    }
    pub const fn pf(addr: u64, code: u32) -> Exc {
        Exc { vector: 14, has_err: true, err: code, cr2: addr }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoReq {
    /// true = I/O port, false = MMIO.
    pub pio: bool,
    /// Port number or guest-physical address.
    pub addr: u64,
    pub size: u8,
    pub write: bool,
    /// Value to write (writes only).
    pub data: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemRes<T> {
    Ok(T),
    /// Not RAM: the access is MMIO at this guest-physical address.
    Io(u64),
    Fault(Exc),
}

/// Memory as the emulator sees it: linear addresses, translated by the embedder (walker + memslots).
pub trait Env {
    fn read(&mut self, lin: u64, size: usize) -> MemRes<u64>;
    fn write(&mut self, lin: u64, size: usize, val: u64) -> MemRes<()>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Instruction retired, RIP advanced.
    Done,
    /// Batch limit hit mid-REP, or a LOCK operation turned out to be on RAM: state is consistent, let the guest go on from it.
    Restart,
    /// Perform this access, then [`Emul::resume`].
    Io(IoReq),
    Exception(Exc),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// 88/89/8A/8B: `store` = reg -> r/m.
    MovRm { store: bool },
    /// A0-A3.
    MovMoffs { store: bool },
    /// C6/C7 with r/m destination.
    MovImm,
    Movzx,
    Movsx,
    Movsxd,
    Movs,
    Stos,
    Ins,
    Outs,
    /// 38/39 (`rm_dest`: flags of r/m - reg) and 3A/3B (reg - r/m).
    CmpRm { rm_dest: bool },
    /// 80/81/83 /7: flags of r/m - imm.
    CmpImm,
    /// 00-33: ALU operation `op` (0 ADD, 1 OR, 2 ADC, 3 SBB, 4 AND, 5 SUB, 6 XOR) on memory and a register; `store`:
    /// the memory operand is the destination.
    AluRm { op: u8, store: bool },
    /// 80/81/83 /0-6: ALU operation on memory and an immediate.
    AluImm { op: u8 },
    /// 84/85: flags of r/m & reg.
    TestRm,
    /// F6/F7 /0 (and the /1 alias): flags of r/m & imm.
    TestImm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModRm {
    pub md: u8,
    /// reg field with REX.R.
    pub reg: u8,
    /// rm field with REX.B (register form) .
    pub rm: u8,
}

/// A decoded instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Insn {
    pub len: u8,
    pub kind: Kind,
    /// Operand (destination) size in bytes: 1, 2, 4, 8.
    pub opsz: u8,
    /// Source size for MOVZX/MOVSX/MOVSXD.
    pub srcsz: u8,
    /// Address size in bytes: 2, 4, 8.
    pub adsz: u8,
    /// Effective segment for the explicit/source operand (override or default).
    pub seg: u8,
    pub segov: bool,
    pub rep: bool,
    pub lock: bool,
    pub rex: bool,
    pub modrm: Option<ModRm>,
    pub base: Option<u8>,
    pub index: Option<u8>,
    pub scale: u8,
    pub disp: i64,
    pub riprel: bool,
    pub imm: u64,
}

struct Cur<'a> {
    b: &'a [u8],
    pos: usize,
}

impl Cur<'_> {
    fn u8(&mut self) -> Result<u8, DecErr> {
        if self.pos >= 15 {
            return Err(DecErr::Invalid);
        }
        let v = *self.b.get(self.pos).ok_or(DecErr::NeedMore)?;
        self.pos += 1;
        Ok(v)
    }
    fn int(&mut self, n: usize) -> Result<u64, DecErr> {
        let mut v = 0u64;
        for i in 0..n {
            v |= (self.u8()? as u64) << (8 * i);
        }
        Ok(v)
    }
    fn sint(&mut self, n: usize) -> Result<i64, DecErr> {
        let v = self.int(n)?;
        let sh = 64 - 8 * n as u32;
        Ok(((v << sh) as i64) >> sh)
    }
}

impl Insn {
    /// Decode one instruction from `bytes` (up to 15 used).
    pub fn decode(mode: CpuMode, bytes: &[u8]) -> Result<Insn, DecErr> {
        let mut c = Cur { b: bytes, pos: 0 };
        let long = mode == CpuMode::Long;
        let (mut p66, mut p67, mut rep, mut lock) = (false, false, false, false);
        let mut segov: Option<u8> = None;
        let mut rex = 0u8;
        let mut op;
        loop {
            op = c.u8()?;
            match op {
                0x66 => p66 = true,
                0x67 => p67 = true,
                0xf2 | 0xf3 => rep = true,
                0xf0 => lock = true,
                0x26 => segov = Some(ES as u8),
                0x2e => segov = Some(CS as u8),
                0x36 => segov = Some(SS as u8),
                0x3e => segov = Some(DS as u8),
                0x64 => segov = Some(FS as u8),
                0x65 => segov = Some(GS as u8),
                // REX (64-bit mode only; elsewhere INC/DEC, outside the set). Only the last one, and only when
                // directly before the opcode, is effective: a following legacy prefix cancels it.
                0x40..=0x4f if long => {
                    rex = op;
                    continue;
                }
                _ => break,
            }
            rex = 0;
        }
        if lock && !((op < 0x34 && op & 7 < 2) || matches!(op, 0x80 | 0x81 | 0x83)) {
            // LOCK is #UD but on a read-modify-write of memory (of those, only the ALU forms are in the set).
            return Err(DecErr::Invalid);
        }
        let rex_w = rex & 8 != 0;
        let has_rex = rex != 0;
        let default_op: u8 = match mode {
            CpuMode::Real | CpuMode::Prot16 => 2,
            _ => 4,
        };
        let mut opsz = if rex_w {
            8
        } else if p66 {
            if default_op == 2 {
                4
            } else {
                2
            }
        } else {
            default_op
        };
        let adsz: u8 = match (mode, p67) {
            (CpuMode::Long, false) => 8,
            (CpuMode::Long, true) => 4,
            (CpuMode::Prot32, false) => 4,
            (CpuMode::Prot32, true) => 2,
            (_, false) => 2,
            (_, true) => 4,
        };
        let mut i = Insn {
            len: 0,
            kind: Kind::Movs,
            opsz,
            srcsz: 0,
            adsz,
            seg: segov.unwrap_or(DS as u8),
            segov: segov.is_some(),
            rep,
            lock,
            rex: has_rex,
            modrm: None,
            base: None,
            index: None,
            scale: 0,
            disp: 0,
            riprel: false,
            imm: 0,
        };
        let mut want_modrm = false;
        match op {
            0x88 | 0x8a => {
                i.kind = Kind::MovRm { store: op == 0x88 };
                opsz = 1;
                want_modrm = true;
            }
            0x89 | 0x8b => {
                i.kind = Kind::MovRm { store: op == 0x89 };
                want_modrm = true;
            }
            0x38..=0x3b => {
                i.kind = Kind::CmpRm { rm_dest: op < 0x3a };
                if op & 1 == 0 {
                    opsz = 1;
                }
                want_modrm = true;
            }
            0x00..=0x33 if op & 7 < 4 => {
                i.kind = Kind::AluRm { op: op >> 3, store: op & 2 == 0 };
                if op & 1 == 0 {
                    opsz = 1;
                }
                want_modrm = true;
            }
            0x84 | 0x85 => {
                i.kind = Kind::TestRm;
                if op == 0x84 {
                    opsz = 1;
                }
                want_modrm = true;
            }
            0x80 | 0x81 | 0x83 => {
                i.kind = Kind::CmpImm;
                if op == 0x80 {
                    opsz = 1;
                }
                want_modrm = true;
            }
            0xf6 | 0xf7 => {
                i.kind = Kind::TestImm;
                if op == 0xf6 {
                    opsz = 1;
                }
                want_modrm = true;
            }
            0xc6 | 0xc7 => {
                i.kind = Kind::MovImm;
                if op == 0xc6 {
                    opsz = 1;
                }
                want_modrm = true;
            }
            0xa0..=0xa3 => {
                i.kind = Kind::MovMoffs { store: op >= 0xa2 };
                if op & 1 == 0 {
                    opsz = 1;
                }
                i.disp = c.int(adsz as usize)? as i64;
            }
            0x63 => {
                if !long {
                    return Err(DecErr::Unsupported);
                }
                i.kind = Kind::Movsxd;
                i.srcsz = 4;
                want_modrm = true;
            }
            0x0f => {
                let o2 = c.u8()?;
                match o2 {
                    0xb6 | 0xb7 | 0xbe | 0xbf => {
                        i.kind = if o2 < 0xb8 { Kind::Movzx } else { Kind::Movsx };
                        i.srcsz = if o2 & 1 == 0 { 1 } else { 2 };
                        want_modrm = true;
                    }
                    _ => return Err(DecErr::Unsupported),
                }
            }
            0xa4 | 0xa5 | 0xaa | 0xab | 0x6c | 0x6d | 0x6e | 0x6f => {
                i.kind = match op {
                    0xa4 | 0xa5 => Kind::Movs,
                    0xaa | 0xab => Kind::Stos,
                    0x6c | 0x6d => Kind::Ins,
                    _ => Kind::Outs,
                };
                if op & 1 == 0 {
                    opsz = 1;
                } else if matches!(i.kind, Kind::Ins | Kind::Outs) && opsz == 8 {
                    opsz = 4; // port I/O is at most 32 bits
                }
            }
            _ => return Err(DecErr::Unsupported),
        }
        if want_modrm {
            let m = c.u8()?;
            let md = m >> 6;
            let reg = ((m >> 3) & 7) | ((rex & 4) << 1);
            let rm = (m & 7) | ((rex & 1) << 3);
            i.modrm = Some(ModRm { md, reg, rm });
            if matches!(i.kind, Kind::MovImm) && (m >> 3) & 7 != 0 {
                return Err(DecErr::Unsupported); // C6/C7 /1-7 (XABORT/XBEGIN at F8 included)
            }
            let ext = (m >> 3) & 7;
            match i.kind {
                Kind::CmpImm if ext != 7 => i.kind = Kind::AluImm { op: ext },
                Kind::CmpImm if lock => return Err(DecErr::Invalid),
                _ => {}
            }
            match i.kind {
                // The register forms access no memory: they never need the emulator.
                Kind::AluRm { .. } | Kind::AluImm { .. } if md == 3 => return Err(DecErr::Unsupported),
                Kind::TestImm if ext > 1 => return Err(DecErr::Unsupported), // NOT/NEG/MUL/IMUL/DIV/IDIV
                _ => {}
            }
            if md != 3 {
                if adsz == 2 {
                    decode_ea16(&mut c, &mut i, md, m & 7)?;
                } else {
                    decode_ea32(&mut c, &mut i, md, m & 7, rex, long)?;
                }
            }
        }
        if i.kind == Kind::MovImm {
            let n = if opsz == 1 {
                1
            } else if opsz == 2 {
                2
            } else {
                4
            };
            i.imm = c.sint(n)? as u64;
        }
        if matches!(i.kind, Kind::CmpImm | Kind::TestImm | Kind::AluImm { .. }) {
            // 83 takes a sign-extended imm8; the others imm8 / imm16 / imm32 (sign-extended for 64-bit operands)
            let n = if op == 0x83 || opsz == 1 {
                1
            } else if opsz == 2 {
                2
            } else {
                4
            };
            i.imm = c.sint(n)? as u64;
        }
        i.opsz = opsz;
        i.len = c.pos as u8;
        Ok(i)
    }
}

fn decode_ea16(c: &mut Cur, i: &mut Insn, md: u8, rm: u8) -> Result<(), DecErr> {
    let (b, x): (Option<u8>, Option<u8>) = match rm {
        0 => (Some(RBX as u8), Some(RSI as u8)),
        1 => (Some(RBX as u8), Some(RDI as u8)),
        2 => (Some(RBP as u8), Some(RSI as u8)),
        3 => (Some(RBP as u8), Some(RDI as u8)),
        4 => (Some(RSI as u8), None),
        5 => (Some(RDI as u8), None),
        6 => (Some(RBP as u8), None),
        _ => (Some(RBX as u8), None),
    };
    i.base = b;
    i.index = x;
    match md {
        0 if rm == 6 => {
            i.base = None;
            i.disp = c.sint(2)?;
        }
        1 => i.disp = c.sint(1)?,
        2 => i.disp = c.sint(2)?,
        _ => {}
    }
    if i.base == Some(RBP as u8) && !i.segov {
        i.seg = SS as u8;
    }
    Ok(())
}

fn decode_ea32(c: &mut Cur, i: &mut Insn, md: u8, rm: u8, rex: u8, long: bool) -> Result<(), DecErr> {
    let rexb = (rex & 1) << 3;
    let rexx = (rex & 2) << 2;
    let mut disp32 = false;
    if rm == 4 {
        let sib = c.u8()?;
        i.scale = sib >> 6;
        let idx = ((sib >> 3) & 7) | rexx;
        let bs = sib & 7;
        if idx != 4 {
            i.index = Some(idx);
        }
        if bs == 5 && md == 0 {
            disp32 = true;
        } else {
            i.base = Some(bs | rexb);
        }
    } else if rm == 5 && md == 0 {
        disp32 = true;
        i.riprel = long;
    } else {
        i.base = Some(rm | rexb);
    }
    match md {
        0 => {
            if disp32 {
                i.disp = c.sint(4)?;
            }
        }
        1 => i.disp = c.sint(1)?,
        _ => i.disp = c.sint(4)?,
    }
    // default segment SS for EBP/ESP based forms (matters outside 64-bit mode only)
    if matches!(i.base, Some(4) | Some(5)) && !i.segov {
        i.seg = SS as u8;
    }
    Ok(())
}


#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pend {
    None,
    /// Read completion for a load form: write the register.
    LoadReg,
    /// MOVS source read done; write the destination next.
    MovsSrc,
    /// INS port read done; write memory next.
    InsPort,
    /// OUTS memory read done; write the port next.
    OutsMem,
    /// Read completion for a compare / test: compute the flags.
    Flags,
    /// Read of an ALU operation done: compute, then write the register or the memory.
    Alu,
    /// The access finished; step / retire.
    Retire,
}

/// Device accesses of one instruction that may be served inside the kernel before the vCPU loop gets control back.
pub const MAX_KERNEL_ACCESSES: u32 = 64;

/// Bounds the work of one REP string instruction on devices inside the kernel (LAPIC page, ioeventfd)
/// between two returns to the vCPU loop.
#[derive(Default)]
pub struct KernelBudget {
    n: u32,
    /// The last access was a read: a write that follows may store its value, and going back would read twice.
    read: bool,
}

impl KernelBudget {
    /// Go back to the vCPU loop instead of performing `req`? Only where the registers stand at the start of an
    /// iteration, so the guest can execute the instruction again from there.
    pub fn stop_before(&self, req: &IoReq) -> bool {
        self.n >= MAX_KERNEL_ACCESSES && !(req.write && self.read)
    }
    /// `req` was served inside the kernel.
    pub fn served(&mut self, req: &IoReq) {
        self.n = self.n.saturating_add(1);
        self.read = !req.write;
    }
}

/// A decoded instruction plus the progress needed to resume after an I/O exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Emul {
    pub insn: Insn,
    pend: Pend,
}

fn mask(sz: u8) -> u64 {
    match sz {
        1 => 0xff,
        2 => 0xffff,
        4 => 0xffff_ffff,
        _ => u64::MAX,
    }
}

fn sext(v: u64, sz: u8) -> u64 {
    let sh = 64 - 8 * sz as u32;
    (((v << sh) as i64) >> sh) as u64
}

/// `a op b` at `sz` bytes (operands masked to it): the result and the six status flags. `op` is the ModRM.reg numbering:
/// 0 ADD, 1 OR, 2 ADC, 3 SBB, 4 AND, 5 SUB, 6 XOR (AF of the logical ones is undefined; 0 here).
fn alu(op: u8, a: u64, b: u64, carry: bool, sz: u8) -> (u64, u64) {
    let msb = 1u64 << (8 * sz as u32 - 1);
    let c = (carry && (op == 2 || op == 3)) as u64;
    let (res, cf, af, of);
    match op {
        0 | 2 => {
            let full = a as u128 + b as u128 + c as u128;
            res = full as u64 & mask(sz);
            cf = full > mask(sz) as u128;
            af = (a ^ b ^ res) & 0x10 != 0;
            of = !(a ^ b) & (a ^ res) & msb != 0;
        }
        3 | 5 => {
            res = a.wrapping_sub(b).wrapping_sub(c) & mask(sz);
            cf = (a as u128) < b as u128 + c as u128;
            af = (a ^ b ^ res) & 0x10 != 0;
            of = (a ^ b) & (a ^ res) & msb != 0;
        }
        _ => {
            res = match op { 1 => a | b, 4 => a & b, _ => a ^ b };
            (cf, af, of) = (false, false, false);
        }
    }
    let f = cf as u64 * RFLAGS_CF
        | ((res as u8).count_ones() & 1 == 0) as u64 * RFLAGS_PF
        | af as u64 * RFLAGS_AF
        | (res == 0) as u64 * RFLAGS_ZF
        | (res & msb != 0) as u64 * RFLAGS_SF
        | of as u64 * RFLAGS_OF;
    (res, f)
}

fn get_reg(r: &Regs, n: u8, sz: u8, rex: bool) -> u64 {
    if sz == 1 && !rex && (4..8).contains(&n) {
        (r.gpr[(n - 4) as usize] >> 8) & 0xff
    } else {
        r.gpr[n as usize] & mask(sz)
    }
}

fn set_reg(r: &mut Regs, n: u8, sz: u8, rex: bool, v: u64) {
    if sz == 1 && !rex && (4..8).contains(&n) {
        let g = &mut r.gpr[(n - 4) as usize];
        *g = (*g & !0xff00) | ((v & 0xff) << 8);
        return;
    }
    let g = &mut r.gpr[n as usize & 15];
    match sz {
        1 => *g = (*g & !0xff) | (v & 0xff),
        2 => *g = (*g & !0xffff) | (v & 0xffff),
        4 => *g = v & 0xffff_ffff,
        _ => *g = v,
    }
}

impl Emul {
    pub fn decode(mode: CpuMode, bytes: &[u8]) -> Result<Emul, DecErr> {
        Ok(Emul { insn: Insn::decode(mode, bytes)?, pend: Pend::None })
    }

    /// Linear address of `size` bytes at `seg`:`ea`, or the exception the access takes.
    fn lin(&self, r: &Regs, seg: usize, ea: u64, size: u8, write: bool) -> Result<u64, Exc> {
        let ea = ea & mask(self.insn.adsz);
        if r.mode == CpuMode::Long {
            let b = if seg == FS || seg == GS { r.seg_base[seg] } else { 0 };
            let l = b.wrapping_add(ea);
            let ok = if r.la57 { ((l as i64) << 7 >> 7) as u64 == l } else { ((l as i64) << 16 >> 16) as u64 == l };
            if !ok {
                return Err(if seg == SS { Exc::ss0() } else { Exc::gp0() });
            }
            Ok(l)
        } else if !r.seg[seg].allows(ea, size, write, r.mode != CpuMode::Real) {
            Err(if seg == SS { Exc::ss0() } else { Exc::gp0() })
        } else {
            Ok(r.seg_base[seg].wrapping_add(ea) & 0xffff_ffff)
        }
    }

    fn modrm_ea(&self, r: &Regs) -> u64 {
        let i = &self.insn;
        let mut ea = i.disp as u64;
        if i.riprel {
            ea = ea.wrapping_add(r.rip).wrapping_add(i.len as u64);
        }
        if let Some(b) = i.base {
            ea = ea.wrapping_add(r.gpr[b as usize]);
        }
        if let Some(x) = i.index {
            ea = ea.wrapping_add(r.gpr[x as usize] << (i.scale & 3));
        }
        ea
    }

    /// Linear address of the explicit memory operand (r/m or moffs) for a read or write of `size` bytes.
    pub fn mem_lin(&self, r: &Regs, size: u8, write: bool) -> Result<u64, Exc> {
        let ea = if matches!(self.insn.kind, Kind::MovMoffs { .. }) { self.insn.disp as u64 } else { self.modrm_ea(r) };
        self.lin(r, self.insn.seg as usize, ea, size, write)
    }

    fn retire(&self, r: &mut Regs) {
        let n = r.rip.wrapping_add(self.insn.len as u64);
        r.rip = match r.mode {
            CpuMode::Long => n,
            CpuMode::Prot32 => n & 0xffff_ffff,
            _ => n & 0xffff,
        };
    }

    fn is_string(&self) -> bool {
        matches!(self.insn.kind, Kind::Movs | Kind::Stos | Kind::Ins | Kind::Outs)
    }

    /// Start execution. Registers are only modified at access completion points, so [`Outcome::Restart`] and
    /// exceptions leave a consistent, restartable state.
    pub fn run(&mut self, r: &mut Regs, env: &mut dyn Env) -> Outcome {
        self.pend = Pend::None;
        if self.insn.rep && self.is_string() && r.gpr[RCX] & mask(self.insn.adsz) == 0 {
            self.retire(r);
            return Outcome::Done;
        }
        self.go(r, env)
    }

    /// Continue after the [`Outcome::Io`] access completed; `data` is the value read (ignored for writes).
    pub fn resume(&mut self, r: &mut Regs, env: &mut dyn Env, data: u64) -> Outcome {
        let i = self.insn;
        let p = self.pend;
        self.pend = Pend::None;
        let o = match p {
            Pend::LoadReg => {
                self.load_complete(r, data);
                None
            }
            Pend::Flags => {
                self.flags_complete(r, data);
                None
            }
            Pend::Alu => self.alu_complete(r, env, data),
            Pend::Retire => None,
            Pend::MovsSrc | Pend::InsPort => match self.lin(r, ES, r.gpr[RDI], i.opsz, true) {
                Ok(dst) => self.put(env, dst, data & mask(i.opsz)),
                Err(e) => Some(Outcome::Exception(e)),
            },
            Pend::OutsMem => {
                self.pend = Pend::Retire;
                Some(Outcome::Io(IoReq { pio: true, addr: r.gpr[RDX] & 0xffff, size: i.opsz, write: true, data: data & mask(i.opsz) }))
            }
            Pend::None => Some(Outcome::Exception(Exc::ud())),
        };
        match o {
            Some(o) => o,
            None => self.after(r, env),
        }
    }

    /// An iteration's access completed: step registers, then retire or run the next iteration.
    fn after(&mut self, r: &mut Regs, env: &mut dyn Env) -> Outcome {
        if self.complete_iter(r) {
            Outcome::Done
        } else {
            self.go(r, env)
        }
    }

    fn go(&mut self, r: &mut Regs, env: &mut dyn Env) -> Outcome {
        for _ in 0..REP_BATCH {
            if let Some(o) = self.once(r, env) {
                return o;
            }
            if self.complete_iter(r) {
                return Outcome::Done;
            }
        }
        Outcome::Restart
    }

    fn load_complete(&self, r: &mut Regs, data: u64) {
        let i = self.insn;
        let (dst, v) = match i.kind {
            Kind::MovMoffs { .. } => (RAX as u8, data & mask(i.opsz)),
            Kind::Movzx => (i.modrm.unwrap().reg, data & mask(i.srcsz)),
            Kind::Movsx | Kind::Movsxd => (i.modrm.unwrap().reg, sext(data & mask(i.srcsz), i.srcsz)),
            _ => (i.modrm.unwrap().reg, data & mask(i.opsz)),
        };
        set_reg(r, dst, i.opsz, i.rex, v);
    }

    /// Compute RFLAGS for a compare / test given the r/m operand value (the other operand is a register or imm).
    fn flags_complete(&self, r: &mut Regs, rmval: u64) {
        let i = self.insn;
        let sz = i.opsz;
        let m = i.modrm.unwrap();
        let regv = get_reg(r, m.reg, sz, i.rex);
        let rm = rmval & mask(sz);
        let imm = i.imm & mask(sz);
        let (a, b, sub) = match i.kind {
            Kind::CmpRm { rm_dest: true } => (rm, regv, true),
            Kind::CmpRm { rm_dest: false } => (regv, rm, true),
            Kind::CmpImm => (rm, imm, true),
            Kind::TestRm => (rm, regv, false),
            _ => (rm, imm, false),
        };
        r.rflags = (r.rflags & !RFLAGS_ARITH) | alu(if sub { 5 } else { 4 }, a, b, false, sz).1;
    }

    /// The memory operand of an ALU operation is read: compute, write the result back (memory or register), set the
    /// flags. A fault of the write leaves the flags alone. `None` = done, `Some` = the write is I/O or an exception.
    fn alu_complete(&mut self, r: &mut Regs, env: &mut dyn Env, memval: u64) -> Option<Outcome> {
        let i = self.insn;
        let (sz, m) = (i.opsz, i.modrm.unwrap());
        let mem = memval & mask(sz);
        let regv = get_reg(r, m.reg, sz, i.rex);
        let cf = r.rflags & RFLAGS_CF != 0;
        let (op, a, b, store) = match i.kind {
            Kind::AluRm { op, store: true } => (op, mem, regv, true),
            Kind::AluRm { op, .. } => (op, regv, mem, false),
            Kind::AluImm { op } => (op, mem, i.imm & mask(sz), true),
            _ => return Some(Outcome::Exception(Exc::ud())),
        };
        let (res, f) = alu(op, a, b, cf, sz);
        let o = if store {
            match self.mem_lin(r, sz, true) {
                Ok(l) => self.put(env, l, res),
                Err(e) => Some(Outcome::Exception(e)),
            }
        } else {
            set_reg(r, m.reg, sz, i.rex, res);
            None
        };
        if !matches!(o, Some(Outcome::Exception(_))) {
            r.rflags = (r.rflags & !RFLAGS_ARITH) | f;
        }
        o
    }

    /// Memory write; `None` = done, `Some` = I/O or exception.
    fn put(&mut self, env: &mut dyn Env, lin: u64, v: u64) -> Option<Outcome> {
        match env.write(lin, self.insn.opsz as usize, v) {
            MemRes::Ok(()) => None,
            MemRes::Io(gpa) => {
                self.pend = Pend::Retire;
                Some(Outcome::Io(IoReq { pio: false, addr: gpa, size: self.insn.opsz, write: true, data: v }))
            }
            MemRes::Fault(e) => Some(Outcome::Exception(e)),
        }
    }

    /// Memory read into `Ok(value)`, or the outcome to return (pend set for I/O).
    fn get(&mut self, env: &mut dyn Env, lin: u64, size: u8, next: Pend) -> Result<u64, Outcome> {
        match env.read(lin, size as usize) {
            MemRes::Ok(v) => Ok(v),
            MemRes::Io(gpa) => {
                self.pend = next;
                Err(Outcome::Io(IoReq { pio: false, addr: gpa, size, write: false, data: 0 }))
            }
            MemRes::Fault(e) => Err(Outcome::Exception(e)),
        }
    }

    /// Perform one iteration's accesses. `None` = all done, call `complete_iter`.
    fn once(&mut self, r: &mut Regs, env: &mut dyn Env) -> Option<Outcome> {
        let i = self.insn;
        let m = i.modrm;
        let regform = m.map(|m| m.md == 3).unwrap_or(false);
        match i.kind {
            Kind::MovRm { store: true } => {
                let m = m.unwrap();
                let v = get_reg(r, m.reg, i.opsz, i.rex);
                if regform {
                    set_reg(r, m.rm, i.opsz, i.rex, v);
                    return None;
                }
                let l = self.mem_lin(r, i.opsz, true).map_err(Outcome::Exception);
                match l {
                    Ok(l) => self.put(env, l, v),
                    Err(o) => Some(o),
                }
            }
            Kind::MovImm => {
                let m = m.unwrap();
                let v = if i.opsz == 8 { i.imm } else { i.imm & mask(i.opsz) };
                if regform {
                    set_reg(r, m.rm, i.opsz, i.rex, v);
                    return None;
                }
                match self.mem_lin(r, i.opsz, true) {
                    Ok(l) => self.put(env, l, v),
                    Err(e) => Some(Outcome::Exception(e)),
                }
            }
            Kind::MovMoffs { store: true } => match self.mem_lin(r, i.opsz, true) {
                Ok(l) => self.put(env, l, r.gpr[RAX] & mask(i.opsz)),
                Err(e) => Some(Outcome::Exception(e)),
            },
            Kind::MovRm { store: false } | Kind::MovMoffs { store: false } | Kind::Movzx | Kind::Movsx | Kind::Movsxd => {
                let rdsz = if matches!(i.kind, Kind::Movzx | Kind::Movsx | Kind::Movsxd) { i.srcsz } else { i.opsz };
                let v = if regform {
                    get_reg(r, m.unwrap().rm, rdsz, i.rex)
                } else {
                    let l = match self.mem_lin(r, rdsz, false) {
                        Ok(l) => l,
                        Err(e) => return Some(Outcome::Exception(e)),
                    };
                    match self.get(env, l, rdsz, Pend::LoadReg) {
                        Ok(v) => v,
                        Err(o) => return Some(o),
                    }
                };
                self.load_complete(r, v);
                None
            }
            Kind::CmpRm { .. } | Kind::CmpImm | Kind::TestRm | Kind::TestImm => {
                let v = if regform {
                    get_reg(r, m.unwrap().rm, i.opsz, i.rex)
                } else {
                    let l = match self.mem_lin(r, i.opsz, false) {
                        Ok(l) => l,
                        Err(e) => return Some(Outcome::Exception(e)),
                    };
                    match self.get(env, l, i.opsz, Pend::Flags) {
                        Ok(v) => v,
                        Err(o) => return Some(o),
                    }
                };
                self.flags_complete(r, v);
                None
            }
            Kind::AluRm { .. } | Kind::AluImm { .. } => {
                // A store form needs the right to write before it reads: a device must not see the read of an instruction
                // that then faults.
                let l = match self.mem_lin(r, i.opsz, !matches!(i.kind, Kind::AluRm { store: false, .. })) {
                    Ok(l) => l,
                    Err(e) => return Some(Outcome::Exception(e)),
                };
                let v = match self.get(env, l, i.opsz, Pend::Alu) {
                    Ok(v) => v,
                    Err(o) => return Some(o),
                };
                if i.lock {
                    // RAM after all (the mapping changed under us): only the CPU can do it atomically.
                    return Some(Outcome::Restart);
                }
                self.alu_complete(r, env, v)
            }
            Kind::Movs => {
                let (src, dst) = match (self.lin(r, i.seg as usize, r.gpr[RSI], i.opsz, false), self.lin(r, ES, r.gpr[RDI], i.opsz, true)) {
                    (Ok(s), Ok(d)) => (s, d),
                    (Err(e), _) | (_, Err(e)) => return Some(Outcome::Exception(e)),
                };
                let v = match self.get(env, src, i.opsz, Pend::MovsSrc) {
                    Ok(v) => v,
                    Err(o) => return Some(o),
                };
                self.put(env, dst, v)
            }
            Kind::Stos => match self.lin(r, ES, r.gpr[RDI], i.opsz, true) {
                Ok(dst) => self.put(env, dst, r.gpr[RAX] & mask(i.opsz)),
                Err(e) => Some(Outcome::Exception(e)),
            },
            Kind::Ins => {
                if let Err(e) = self.lin(r, ES, r.gpr[RDI], i.opsz, true) {
                    return Some(Outcome::Exception(e));
                }
                self.pend = Pend::InsPort;
                Some(Outcome::Io(IoReq { pio: true, addr: r.gpr[RDX] & 0xffff, size: i.opsz, write: false, data: 0 }))
            }
            Kind::Outs => {
                let src = match self.lin(r, i.seg as usize, r.gpr[RSI], i.opsz, false) {
                    Ok(l) => l,
                    Err(e) => return Some(Outcome::Exception(e)),
                };
                let v = match self.get(env, src, i.opsz, Pend::OutsMem) {
                    Ok(v) => v,
                    Err(o) => return Some(o),
                };
                self.pend = Pend::Retire;
                Some(Outcome::Io(IoReq { pio: true, addr: r.gpr[RDX] & 0xffff, size: i.opsz, write: true, data: v }))
            }
        }
    }

    /// Step index registers / REP count after an iteration. Returns true when the instruction is retired.
    fn complete_iter(&mut self, r: &mut Regs) -> bool {
        let i = self.insn;
        if self.is_string() {
            let step = if r.rflags & RFLAGS_DF != 0 { (i.opsz as u64).wrapping_neg() } else { i.opsz as u64 };
            let am = mask(i.adsz);
            let upd = |r: &mut Regs, n: usize| {
                let v = r.gpr[n].wrapping_add(step) & am;
                r.gpr[n] = if i.adsz == 2 { (r.gpr[n] & !0xffff) | v } else { v };
            };
            match i.kind {
                Kind::Movs => {
                    upd(r, RSI);
                    upd(r, RDI);
                }
                Kind::Stos | Kind::Ins => upd(r, RDI),
                _ => upd(r, RSI),
            }
            if i.rep {
                let c = r.gpr[RCX].wrapping_sub(1) & am;
                r.gpr[RCX] = if i.adsz == 2 { (r.gpr[RCX] & !0xffff) | c } else { c };
                if c != 0 {
                    return false;
                }
            }
        }
        self.retire(r);
        true
    }
}

/// [`Env`] over the guest page walker + a RAM/MMIO classifier. `is_mmio(gpa)` says a gpa is not RAM.
pub struct WalkEnv<'a> {
    pub mem: &'a mut dyn GuestPhys,
    pub cfg: WalkCfg,
    pub is_mmio: &'a dyn Fn(u64) -> bool,
}

impl WalkEnv<'_> {
    fn xlate(&mut self, lin: u64, acc: Access) -> Result<u64, Exc> {
        match walk::walk(self.mem, &self.cfg, lin, acc) {
            Ok(t) => Ok(t.gpa),
            Err(WalkErr::Fault { addr, code }) => Err(Exc::pf(addr, code)),
            Err(WalkErr::NonCanonical) => Err(Exc::gp0()),
            // paging structures outside RAM: report as a not-present fault rather than inventing data
            Err(WalkErr::BadPhys(_)) => Err(Exc::pf(lin, acc_code(&self.cfg, acc))),
        }
    }
}

fn acc_code(cfg: &WalkCfg, acc: Access) -> u32 {
    (if acc.write { walk::PF_W } else { 0 }) | if cfg.cpl == 3 { walk::PF_U } else { 0 }
}

impl Env for WalkEnv<'_> {
    fn read(&mut self, lin: u64, size: usize) -> MemRes<u64> {
        let mut out = [0u8; 8];
        let mut done = 0;
        while done < size {
            let a = lin.wrapping_add(done as u64);
            let gpa = match self.xlate(a, Access::READ) {
                Ok(g) => g,
                Err(e) => return MemRes::Fault(e),
            };
            if (self.is_mmio)(gpa) {
                return MemRes::Io(gpa);
            }
            let n = (size - done).min(0x1000 - (gpa & 0xfff) as usize);
            if !self.mem.read(gpa, &mut out[done..done + n]) {
                return MemRes::Io(gpa);
            }
            done += n;
        }
        MemRes::Ok(u64::from_le_bytes(out))
    }

    fn write(&mut self, lin: u64, size: usize, val: u64) -> MemRes<()> {
        let b = val.to_le_bytes();
        // translate every page first so a fault on the second page writes nothing
        let mut parts = [(0u64, 0usize, 0usize); 2];
        let mut np = 0;
        let mut done = 0;
        while done < size {
            let a = lin.wrapping_add(done as u64);
            let gpa = match self.xlate(a, Access::WRITE) {
                Ok(g) => g,
                Err(e) => return MemRes::Fault(e),
            };
            if (self.is_mmio)(gpa) {
                return MemRes::Io(gpa);
            }
            let n = (size - done).min(0x1000 - (gpa & 0xfff) as usize);
            parts[np] = (gpa, done, n);
            np += 1;
            done += n;
        }
        for &(gpa, off, n) in &parts[..np] {
            if !self.mem.write(gpa, &b[off..off + n]) {
                return MemRes::Io(gpa);
            }
        }
        MemRes::Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchErr {
    Exc(Exc),
    Dec(DecErr),
    /// Instruction page not backed by RAM.
    BadPhys(u64),
}

/// Fetch and decode the instruction at `cs_base + rip`. With DecodeAssists the hardware supplies `assist` bytes
/// (VMCB insn_bytes); a complete decode of those is used as is. Otherwise (or when the assist bytes are short/empty,
/// as under nesting where DecodeAssists is not exposed) bytes are fetched through the guest page walker, page by
/// page, so an instruction ending before a not-present next page still decodes.
pub fn fetch_decode(
    mem: &mut dyn GuestPhys,
    cfg: &WalkCfg,
    r: &Regs,
    assist: Option<&[u8]>,
) -> Result<Emul, FetchErr> {
    if let Some(a) = assist {
        if !a.is_empty() {
            match Emul::decode(r.mode, a) {
                Err(DecErr::NeedMore) => {}
                Ok(e) => return Ok(e),
                Err(e) => return Err(FetchErr::Dec(e)),
            }
        }
    }
    let lin0 = if r.mode == CpuMode::Long { r.rip } else { r.seg_base[CS].wrapping_add(r.rip) & 0xffff_ffff };
    let mut buf = [0u8; 15];
    let mut have = 0usize;
    // Bytes of the code segment from RIP on.
    let left = if r.mode == CpuMode::Long { 15 } else { (r.seg[CS].limit as u64 + 1).saturating_sub(r.rip).min(15) as usize };
    loop {
        let lin = if r.mode == CpuMode::Long { lin0.wrapping_add(have as u64) } else { lin0.wrapping_add(have as u64) & 0xffff_ffff };
        let fault = match walk::walk(mem, cfg, lin, Access::FETCH) {
            _ if have >= left => Some(FetchErr::Exc(Exc::gp0())),
            Ok(t) => {
                let n = (left - have).min(0x1000 - (t.gpa & 0xfff) as usize);
                if !mem.read(t.gpa, &mut buf[have..have + n]) {
                    Some(FetchErr::BadPhys(t.gpa))
                } else {
                    have += n;
                    None
                }
            }
            Err(WalkErr::Fault { addr, code }) => Some(FetchErr::Exc(Exc::pf(addr, code))),
            Err(WalkErr::NonCanonical) => Some(FetchErr::Exc(Exc::gp0())),
            Err(WalkErr::BadPhys(g)) => Some(FetchErr::BadPhys(g)),
        };
        match Emul::decode(r.mode, &buf[..have]) {
            Err(DecErr::NeedMore) => match fault {
                Some(f) => return Err(f),
                None if have >= 15 => return Err(FetchErr::Dec(DecErr::Invalid)),
                None => {}
            },
            Ok(e) => return Ok(e),
            Err(e) => return Err(FetchErr::Dec(e)),
        }
    }
}
