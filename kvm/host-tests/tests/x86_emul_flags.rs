//! CMP / TEST flag semantics of the D4 emulator against the host CPU: every case is also executed natively
//! (inline asm + pushfq) and the six arithmetic status flags must be identical, for 8/16/32/64-bit operands.
#![cfg(target_arch = "x86_64")] // the reference is the host CPU itself
use kvm::x86::emul::*;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    /// Random value biased towards the flag edge cases of an `sz`-byte operand.
    fn val(&mut self, sz: u8) -> u64 {
        let m = if sz == 8 { u64::MAX } else { (1u64 << (8 * sz as u32)) - 1 };
        let msb = 1u64 << (8 * sz as u32 - 1);
        let r = self.next();
        let v = match r % 10 {
            0 => 0,
            1 => 1,
            2 => msb,
            3 => msb.wrapping_sub(1),
            4 => m,
            5 => msb.wrapping_add(1),
            6 => 0x0f,
            7 => 0x10,
            _ => self.next(),
        };
        let v = if (r >> 8) % 7 == 0 { v.wrapping_add(self.next() % 3).wrapping_sub(1) } else { v };
        v & m
    }
}

macro_rules! native {
    ($t:ty, $cls:ident, $m:literal, $op:literal, $a:expr, $b:expr) => {{
        let f: u64;
        unsafe {
            core::arch::asm!(
                concat!($op, " {a", $m, "}, {b", $m, "}"),
                "pushfq",
                "pop {f}",
                a = in($cls) $a as $t,
                b = in($cls) $b as $t,
                f = out(reg) f,
            );
        }
        f & RFLAGS_ARITH
    }};
}

/// Flags the host CPU produces for `op a, b` (op: cmp / test) at `sz` bytes.
fn native(sz: u8, cmp: bool, a: u64, b: u64) -> u64 {
    match (sz, cmp) {
        (1, true) => native!(u8, reg_byte, "", "cmp", a, b),
        (2, true) => native!(u16, reg, ":x", "cmp", a, b),
        (4, true) => native!(u32, reg, ":e", "cmp", a, b),
        (8, true) => native!(u64, reg, "", "cmp", a, b),
        (1, false) => native!(u8, reg_byte, "", "test", a, b),
        (2, false) => native!(u16, reg, ":x", "test", a, b),
        (4, false) => native!(u32, reg, ":e", "test", a, b),
        _ => native!(u64, reg, "", "test", a, b),
    }
}

/// Env: every read returns `val`, writes are a bug (CMP/TEST never write memory).
struct Val(u64);
impl Env for Val {
    fn read(&mut self, _: u64, _: usize) -> MemRes<u64> {
        MemRes::Ok(self.0)
    }
    fn write(&mut self, _: u64, _: usize, _: u64) -> MemRes<()> {
        panic!("write")
    }
}

/// Env: every access is MMIO.
struct Mmio;
impl Env for Mmio {
    fn read(&mut self, lin: u64, _: usize) -> MemRes<u64> {
        MemRes::Io(lin)
    }
    fn write(&mut self, lin: u64, _: usize, _: u64) -> MemRes<()> {
        MemRes::Io(lin)
    }
}

fn pfx(sz: u8) -> Vec<u8> {
    match sz {
        2 => vec![0x66],
        8 => vec![0x48],
        _ => vec![],
    }
}

fn imm_bytes(sz: u8, v: u64, imm8: bool) -> Vec<u8> {
    let n = if imm8 || sz == 1 { 1 } else if sz == 2 { 2 } else { 4 };
    v.to_le_bytes()[..n].to_vec()
}

fn sext(v: u64, n: u32) -> u64 {
    let sh = 64 - 8 * n;
    (((v << sh) as i64) >> sh) as u64
}

fn msk(v: u64, sz: u8) -> u64 {
    if sz == 8 { v } else { v & ((1u64 << (8 * sz as u32)) - 1) }
}

struct Case {
    bytes: Vec<u8>,
    /// value of the r/m operand
    rm: u64,
    /// register operand value (reg-operand forms)
    reg: u64,
    /// true = CMP (subtract), false = TEST (and)
    cmp: bool,
    /// operand order: true = flags of (rm OP other), false = (reg OP rm)
    rm_first: bool,
    sz: u8,
    /// false -> AF is architecturally undefined (TEST): not compared
    af: bool,
    /// second operand as the CPU sees it (reg or sign-extended imm)
    other: u64,
}

/// Run `c` on the emulator with initial flags `fl`; `mmio` makes the memory operand an MMIO access.
fn emulate(c: &Case, fl: u64, mmio: bool) -> u64 {
    let mut e = Emul::decode(CpuMode::Long, &c.bytes).unwrap_or_else(|x| panic!("{x:?} {:02x?}", c.bytes));
    assert_eq!(e.insn.len as usize, c.bytes.len(), "{:02x?}", c.bytes);
    assert_eq!(e.insn.opsz, c.sz, "{:02x?}", c.bytes);
    let mut r = Regs::new(CpuMode::Long);
    r.gpr[RAX] = 0x1000;
    r.gpr[RCX] = c.rm;
    r.gpr[RDX] = c.reg;
    r.rip = 0x40_0000;
    r.rflags = fl;
    let before = r.gpr;
    let memform = e.insn.modrm.unwrap().md != 3;
    let o = if mmio {
        assert!(memform);
        let o = e.run(&mut r, &mut Mmio);
        match o {
            Outcome::Io(io) => {
                assert!(!io.pio && !io.write && io.size == c.sz, "{io:?}");
                // flags must not be touched before the access completes
                assert_eq!(r.rflags, fl);
            }
            x => panic!("{x:?}"),
        }
        e.resume(&mut r, &mut Mmio, c.rm)
    } else {
        e.run(&mut r, &mut Val(c.rm))
    };
    assert_eq!(o, Outcome::Done, "{:02x?}", c.bytes);
    assert_eq!(r.rip, 0x40_0000 + c.bytes.len() as u64);
    assert_eq!(r.gpr, before, "no register is written: {:02x?}", c.bytes);
    r.rflags
}

fn check(c: &Case, rng: &mut Rng) {
    let (a, b) = if c.rm_first { (c.rm, c.other) } else { (c.other, c.rm) };
    let mut want = native(c.sz, c.cmp, a, b);
    let junk = rng.next() & RFLAGS_ARITH;
    // non-flag bits (DF, IF, reserved bit 1) must survive
    let fl = junk | 0x2 | 0x200 | RFLAGS_DF;
    // register forms (ModRM mod=3) have no memory operand: only the RAM-less run applies to them
    let memform = Emul::decode(CpuMode::Long, &c.bytes).unwrap().insn.modrm.unwrap().md != 3;
    for mmio in [false, true] {
        if mmio && !memform {
            continue;
        }
        let mut got = emulate(c, fl, mmio);
        assert_eq!(got & !RFLAGS_ARITH, fl & !RFLAGS_ARITH, "non-arith bits changed {:02x?}", c.bytes);
        got &= RFLAGS_ARITH;
        if !c.af {
            got &= !RFLAGS_AF;
            want &= !RFLAGS_AF;
        }
        assert_eq!(got, want, "{:02x?} sz={} cmp={} a={a:#x} b={b:#x} (got {got:#x} want {want:#x})", c.bytes, c.sz, c.cmp);
    }
}

const ITER: usize = 4000;

#[test]
fn cmp_test_reg_forms_match_cpu() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for sz in [1u8, 2, 4, 8] {
        let w = (sz > 1) as u8;
        for _ in 0..ITER {
            let (x, y) = (rng.val(sz), rng.val(sz));
            // r/m = rcx or [rax], reg = rdx; modrm 0xd1 (reg form) / 0x10 (mem form)
            for modrm in [0xd1u8, 0x10] {
                let rm = x;
                let mk = |op: u8| {
                    let mut b = pfx(sz);
                    b.extend([op + w, modrm]);
                    b
                };
                // 38/39: rm - reg
                check(&Case { bytes: mk(0x38), rm, reg: y, cmp: true, rm_first: true, sz, af: true, other: y }, &mut rng);
                // 3A/3B: reg - rm
                check(&Case { bytes: mk(0x3a), rm, reg: y, cmp: true, rm_first: false, sz, af: true, other: y }, &mut rng);
                // 84/85: rm & reg
                check(&Case { bytes: mk(0x84), rm, reg: y, cmp: false, rm_first: true, sz, af: false, other: y }, &mut rng);
            }
        }
    }
}

#[test]
fn cmp_test_imm_forms_match_cpu() {
    let mut rng = Rng(0x1234_5678_9abc_def1);
    for sz in [1u8, 2, 4, 8] {
        let w = (sz > 1) as u8;
        for _ in 0..ITER {
            let x = rng.val(sz);
            for modrm_base in [0xc0u8, 0x00] {
                // reg form: rcx / mem form: [rax]
                let rm_bits = if modrm_base == 0xc0 { 1 } else { 0 };
                // 80/81 /7
                let n = if sz == 1 { 1 } else if sz == 2 { 2 } else { 4 };
                let imm = rng.val(n as u8);
                let mut b = pfx(sz);
                b.extend([0x80 + w, modrm_base | (7 << 3) | rm_bits]);
                b.extend(imm_bytes(sz, imm, false));
                let other = msk(sext(imm, n as u32), sz);
                check(&Case { bytes: b, rm: x, reg: 0, cmp: true, rm_first: true, sz, af: true, other }, &mut rng);
                // F6/F7 /0 and /1 (alias)
                for ext in [0u8, 1] {
                    let mut b = pfx(sz);
                    b.extend([0xf6 + w, modrm_base | (ext << 3) | rm_bits]);
                    b.extend(imm_bytes(sz, imm, false));
                    check(&Case { bytes: b, rm: x, reg: 0, cmp: false, rm_first: true, sz, af: false, other }, &mut rng);
                }
                // 83 /7: imm8 sign-extended (not for 8-bit)
                if sz > 1 {
                    let imm8 = rng.val(1);
                    let mut b = pfx(sz);
                    b.extend([0x83, modrm_base | (7 << 3) | rm_bits]);
                    b.extend(imm_bytes(sz, imm8, true));
                    let other = msk(sext(imm8, 1), sz);
                    check(&Case { bytes: b, rm: x, reg: 0, cmp: true, rm_first: true, sz, af: true, other }, &mut rng);
                }
            }
        }
    }
}

#[test]
fn cmp_test_golden_forms() {
    // the svmgold MMIO forms: test dword [rbx+4], 1 / test byte [rbx+0x14], 8 / cmp [rbx+0x1a], ax
    for (b, name) in [
        (&[0xf7u8, 0x43, 0x04, 1, 0, 0, 0][..], "test r/m32, imm32"),
        (&[0xf6, 0x43, 0x14, 8][..], "test r/m8, imm8"),
        (&[0x66, 0x39, 0x43, 0x1a][..], "cmp r/m16, r16"),
    ] {
        let mut e = Emul::decode(CpuMode::Long, b).unwrap_or_else(|x| panic!("{name}: {x:?}"));
        assert_eq!(e.insn.len as usize, b.len(), "{name}");
        let mut r = Regs::new(CpuMode::Long);
        r.gpr[RBX] = 0xfee0_0000;
        r.gpr[RAX] = 0x0102;
        r.rip = 0x1000;
        let Outcome::Io(io) = e.run(&mut r, &mut Mmio) else { panic!("{name}") };
        let off = match b[0] {
            0xf7 => 4,
            0xf6 => 0x14,
            _ => 0x1a,
        };
        assert_eq!((io.pio, io.write, io.addr), (false, false, 0xfee0_0000 + off));
        assert_eq!(e.resume(&mut r, &mut Mmio, 0), Outcome::Done);
        assert_eq!(r.rip, 0x1000 + b.len() as u64);
        // test with mem=0: ZF=1, PF=1, CF=OF=SF=0; cmp [mem]=0 - ax(0x0102): CF=1, SF clear
        if b[0] != 0x66 {
            assert_eq!(r.rflags & RFLAGS_ARITH, RFLAGS_ZF | RFLAGS_PF, "{name}");
        } else {
            assert_eq!(r.rflags & RFLAGS_ARITH, native(2, true, 0, 0x0102) , "{name}");
        }
    }
}

#[test]
fn cmp_test_unsupported_groups() {
    // 80/81/83 with /0../6 (ADD OR ADC SBB AND SUB XOR) and F6/F7 /2../7 (NOT NEG MUL IMUL DIV IDIV) are outside the set
    for ext in 0u8..8 {
        for op in [0x80u8, 0x81, 0x83] {
            let b = [op, 0x40 | (ext << 3), 0x10, 1, 0, 0, 0];
            let r = Emul::decode(CpuMode::Long, &b);
            if ext == 7 {
                assert!(r.is_ok(), "{op:#x} /7");
            } else {
                assert_eq!(r.err(), Some(DecErr::Unsupported), "{op:#x} /{ext}");
            }
        }
        for op in [0xf6u8, 0xf7] {
            let b = [op, 0x40 | (ext << 3), 0x10, 1, 0, 0, 0];
            let r = Emul::decode(CpuMode::Long, &b);
            if ext < 2 {
                assert!(r.is_ok(), "{op:#x} /{ext}");
            } else {
                assert_eq!(r.err(), Some(DecErr::Unsupported), "{op:#x} /{ext}");
            }
        }
    }
}

#[test]
fn cmp_test_high_byte_regs_and_rex() {
    // cmp ah, bl (38 dc: reg=bl(3), rm=ah(4)): no REX -> AH; with REX it is SPL
    let mut r = Regs::new(CpuMode::Long);
    r.gpr[RAX] = 0x1200;
    r.gpr[RBX] = 0x12;
    r.gpr[RSP] = 0x00;
    r.rflags = 2;
    let mut e = Emul::decode(CpuMode::Long, &[0x38, 0xdc]).unwrap();
    assert_eq!(e.run(&mut r, &mut Val(0)), Outcome::Done);
    assert_eq!(r.rflags & RFLAGS_ARITH, native(1, true, 0x12, 0x12));
    r.rflags = 2;
    let mut e = Emul::decode(CpuMode::Long, &[0x40, 0x38, 0xdc]).unwrap();
    assert_eq!(e.run(&mut r, &mut Val(0)), Outcome::Done);
    assert_eq!(r.rflags & RFLAGS_ARITH, native(1, true, 0, 0x12));
    // REX.R/B: cmp r9d, r10d (45 39 d1: reg=r10, rm=r9)
    let mut r = Regs::new(CpuMode::Long);
    r.gpr[9] = 5;
    r.gpr[10] = 7;
    r.rflags = 2;
    let mut e = Emul::decode(CpuMode::Long, &[0x45, 0x39, 0xd1]).unwrap();
    assert_eq!(e.run(&mut r, &mut Val(0)), Outcome::Done);
    assert_eq!(r.rflags & RFLAGS_ARITH, native(4, true, 5, 7));
}
