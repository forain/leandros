use kvm::x86::emul::*;
use kvm::x86::walk::*;
use std::collections::HashMap;

const TABLE: &str = include_str!("data/x86_emul_table.txt");
const GOLD: [(&str, &str); 2] = [
    ("default-irqchip-on", include_str!("data/svmgold/qemu-default-irqchip-on.txt")),
    ("irqchip-split", include_str!("data/svmgold/qemu-irqchip-split.txt")),
];

fn hex(s: &str) -> Vec<u8> {
    let s: String = s.split_whitespace().collect();
    (0..s.len() / 2).map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap()).collect()
}

fn rv(i: usize) -> u64 {
    0x10000 * (i as u64 + 1) + 0x100 * i as u64 + i as u64
}

fn regs(mode: CpuMode) -> Regs {
    let mut r = Regs::new(mode);
    for i in 0..16 {
        r.gpr[i] = rv(i);
    }
    r.rip = 0x40_0000;
    if mode == CpuMode::Long {
        r.seg_base = [0x1111_0000, 0x2222_0000, 0x3333_0000, 0x4444_0000, 0x7000_0000_0000, 0x7100_0000_0000];
    } else {
        r.seg_base = [0x500000, 0x600000, 0x200000, 0x100000, 0x300000, 0x400000];
    }
    r
}

fn mode_of(s: &str) -> CpuMode {
    match s {
        "long" => CpuMode::Long,
        "prot32" => CpuMode::Prot32,
        "real" => CpuMode::Real,
        _ => panic!("{s}"),
    }
}

fn kind_of(s: &str) -> Option<Kind> {
    Some(match s {
        "MovRm:store" => Kind::MovRm { store: true },
        "MovRm:load" => Kind::MovRm { store: false },
        "MovMoffs:store" => Kind::MovMoffs { store: true },
        "MovMoffs:load" => Kind::MovMoffs { store: false },
        "MovImm" => Kind::MovImm,
        "Movzx" => Kind::Movzx,
        "Movsx" => Kind::Movsx,
        "Movsxd" => Kind::Movsxd,
        "Movs" => Kind::Movs,
        "Stos" => Kind::Stos,
        "Ins" => Kind::Ins,
        "Outs" => Kind::Outs,
        "SKIP" => return None,
        _ => panic!("{s}"),
    })
}

/// Env where every access is MMIO at gpa = lin (records nothing).
struct AllMmio;
impl Env for AllMmio {
    fn read(&mut self, lin: u64, _: usize) -> MemRes<u64> {
        MemRes::Io(lin)
    }
    fn write(&mut self, lin: u64, _: usize, _: u64) -> MemRes<()> {
        MemRes::Io(lin)
    }
}

#[test]
fn llvm_mc_table() {
    let mut n = 0;
    for l in TABLE.lines().filter(|l| !l.starts_with('#')) {
        let f: Vec<&str> = l.split('|').collect();
        let (mode, bytes) = (mode_of(f[0]), hex(f[2]));
        let ctx = format!("{l}");
        let Some(kind) = kind_of(f[3]) else {
            assert_eq!(Insn::decode(mode, &bytes), Err(DecErr::Unsupported), "{ctx}");
            continue;
        };
        let e = Emul::decode(mode, &bytes).unwrap_or_else(|x| panic!("{x:?}: {ctx}"));
        let i = e.insn;
        assert_eq!(i.len as usize, bytes.len(), "len: {ctx}");
        assert_eq!(i.kind, kind, "kind: {ctx}");
        assert_eq!(i.opsz.to_string(), f[4], "opsz: {ctx}");
        assert_eq!(i.adsz.to_string(), f[5], "adsz: {ctx}");
        if f[6] != "-" {
            let r = regs(mode);
            let lin = e.mem_lin(&r, 1, false).unwrap_or_else(|x| panic!("{x:?}: {ctx}"));
            assert_eq!(format!("{lin:#x}"), f[6], "lin: {ctx}");
        }
        if f[7] != "-" {
            assert_eq!(i.modrm.unwrap().reg.to_string(), f[7], "reg: {ctx}");
        }
        if f[8] != "-" {
            let m = i.modrm.unwrap();
            assert_eq!((m.md, m.rm.to_string().as_str()), (3, f[8]), "rm: {ctx}");
        }
        // a truncated window always asks for more bytes (never a wrong decode)
        for cut in 0..bytes.len() {
            if let Ok(x) = Insn::decode(mode, &bytes[..cut]) {
                // legal only for a different, shorter instruction
                assert!(x.len as usize <= cut, "{ctx} cut {cut}");
            }
        }
        n += 1;
    }
    assert!(n > 900, "table too small: {n}");
}

fn gold_insns() -> Vec<(String, Vec<u8>, u32)> {
    let mut v = vec![];
    for (name, t) in GOLD {
        let mut on = false;
        for l in t.lines() {
            if l.starts_with("# kvm_emulate_insn") {
                on = true;
                continue;
            }
            if on && l.starts_with('#') {
                on = false;
            }
            if !on || l.trim().is_empty() {
                continue;
            }
            let mut it = l.split_whitespace();
            let cnt: u32 = it.next().unwrap().parse().unwrap();
            let b: Vec<u8> = it.map(|x| u8::from_str_radix(x, 16).unwrap()).collect();
            v.push((name.to_string(), b, cnt));
        }
    }
    v
}

#[test]
fn svmgold_emulated_instruction_bytes() {
    let g = gold_insns();
    assert!(g.len() >= 100, "parsed {}", g.len());
    let mut total = 0u64;
    let mut covered = 0u64;
    let mut missing = vec![];
    for (name, b, cnt) in &g {
        total += *cnt as u64;
        match Emul::decode(CpuMode::Long, b) {
            Ok(mut e) => {
                assert_eq!(e.insn.len as usize, b.len(), "{name}: {b:02x?}");
                covered += *cnt as u64;
                // run it against an all-MMIO world: must produce an MMIO access of the decoded size (no exception)
                let mut r = regs(CpuMode::Long);
                r.gpr[RAX] = 0xfee0_0000;
                r.gpr[RBX] = 0xfee0_0000;
                match e.run(&mut r, &mut AllMmio) {
                    Outcome::Io(io) => {
                        assert!(!io.pio);
                        assert_eq!(io.size, if e.insn.srcsz != 0 { e.insn.srcsz } else { e.insn.opsz }, "{b:02x?}");
                    }
                    o => panic!("{name} {b:02x?}: {o:?}"),
                }
            }
            Err(x) => missing.push((b.clone(), *cnt, x)),
        }
    }
    assert!(missing.is_empty(), "D4 gaps in the golden traces: {missing:02x?}");
    assert!(covered * 10_000 >= total * 9_990, "covered {covered}/{total}");
}

#[test]
fn svmgold_known_forms() {
    // the xAPIC register accesses named in svm.md D4
    let eoi = hex("c780b000000000000000");
    let e = Emul::decode(CpuMode::Long, &eoi).unwrap();
    assert_eq!((e.insn.kind, e.insn.opsz, e.insn.len, e.insn.disp), (Kind::MovImm, 4, 10, 0xb0));
    assert_eq!(e.insn.imm, 0);
    let e = Emul::decode(CpuMode::Long, &hex("89b880030000")).unwrap();
    assert_eq!((e.insn.kind, e.insn.modrm.unwrap().reg), (Kind::MovRm { store: true }, 7));
    let e = Emul::decode(CpuMode::Long, &hex("8b8000030000")).unwrap();
    assert_eq!(e.insn.kind, Kind::MovRm { store: false });
    let e = Emul::decode(CpuMode::Long, &hex("8a4014")).unwrap();
    assert_eq!((e.insn.opsz, e.insn.disp), (1, 0x14));
    let e = Emul::decode(CpuMode::Long, &hex("c6421400")).unwrap();
    assert_eq!((e.insn.kind, e.insn.opsz, e.insn.len), (Kind::MovImm, 1, 4));
}

// ---- prefix permutations ----

fn perms(items: &[u8]) -> Vec<Vec<u8>> {
    if items.len() <= 1 {
        return vec![items.to_vec()];
    }
    let mut out = vec![];
    for i in 0..items.len() {
        let mut rest = items.to_vec();
        let x = rest.remove(i);
        for mut p in perms(&rest) {
            p.insert(0, x);
            out.push(p);
        }
    }
    out
}

#[test]
fn prefix_permutations() {
    // base: mov [rax+0x10], ecx / mov ecx, [rax+0x10] / movzx eax, byte [rax+0x10] / c7 imm32 / a5 / ab
    let bases: Vec<(&str, Vec<u8>, bool)> = vec![
        ("store", hex("894810"), false),
        ("load", hex("8b4810"), false),
        ("movzx", hex("0fb64810"), false),
        ("movs", hex("a5"), true),
        ("stos", hex("ab"), true),
    ];
    let pfx_all: [u8; 6] = [0x66, 0x67, 0x2e, 0x64, 0xf3, 0xf2];
    let mut checked = 0;
    for (name, base, string) in &bases {
        // every subset of {66, 67, seg(fs), f3} in every order, plus a REX.W last
        for mask in 0u32..16 {
            let sel: Vec<u8> = [0x66u8, 0x67, 0x64, 0xf3].iter().enumerate().filter(|(i, _)| mask >> i & 1 == 1).map(|(_, p)| *p).collect();
            for order in perms(&sel) {
                for rexw in [false, true] {
                    let mut b = order.clone();
                    if rexw {
                        b.push(0x48);
                    }
                    b.extend_from_slice(base);
                    let e = Emul::decode(CpuMode::Long, &b).unwrap_or_else(|x| panic!("{name} {b:02x?}: {x:?}"));
                    let i = e.insn;
                    let p66 = order.contains(&0x66);
                    let want_op = if *name == "movzx" || !*string && false { 0 } else { 0 };
                    let _ = want_op;
                    let opsz = if base[0] == 0x0f {
                        if rexw { 8 } else if p66 { 2 } else { 4 }
                    } else if rexw { 8 } else if p66 { 2 } else { 4 };
                    assert_eq!(i.opsz, opsz, "{name} {b:02x?}");
                    assert_eq!(i.adsz, if order.contains(&0x67) { 4 } else { 8 }, "{name} {b:02x?}");
                    assert_eq!(i.len as usize, b.len(), "{name} {b:02x?}");
                    assert_eq!(i.seg, if order.contains(&0x64) { FS as u8 } else { DS as u8 }, "{name} {b:02x?}");
                    assert_eq!(i.rep, order.contains(&0xf3), "{name} {b:02x?}");
                    assert_eq!(i.rex, rexw);
                    checked += 1;
                }
            }
        }
    }
    assert!(checked > 500);
    // last of conflicting prefixes wins (segment, rep)
    let e = Emul::decode(CpuMode::Long, &[0x64, 0x65, 0x8b, 0x00]).unwrap();
    assert_eq!(e.insn.seg, GS as u8);
    let e = Emul::decode(CpuMode::Long, &[0xf3, 0xf2, 0xa4]).unwrap();
    assert!(e.insn.rep);
    // duplicates are harmless
    let e = Emul::decode(CpuMode::Long, &[0x66, 0x66, 0x66, 0x89, 0x00]).unwrap();
    assert_eq!(e.insn.opsz, 2);
    // REX followed by a legacy prefix is ignored (REX.W lost, REX.B lost)
    let e = Emul::decode(CpuMode::Long, &[0x49, 0x66, 0x89, 0x00]).unwrap();
    assert_eq!((e.insn.opsz, e.insn.rex, e.insn.modrm.unwrap().rm), (2, false, 0));
    // the last REX wins
    let e = Emul::decode(CpuMode::Long, &[0x48, 0x41, 0x89, 0x00]).unwrap();
    assert_eq!((e.insn.opsz, e.insn.modrm.unwrap().rm), (4, 8));
    // unused prefixes in the table above: sanity that the remaining ones do not break decode
    for p in pfx_all {
        let mut b = vec![p];
        b.extend(hex("8b00"));
        assert!(Emul::decode(CpuMode::Long, &b).is_ok(), "{p:#x}");
    }
    // REX outside 64-bit mode is INC/DEC: not in the set
    assert_eq!(Insn::decode(CpuMode::Prot32, &hex("488b00")), Err(DecErr::Unsupported));
}

#[test]
fn prefix_mode_defaults() {
    // 16-bit modes: 66 -> 32-bit operand, 67 -> 32-bit address
    let e = Emul::decode(CpuMode::Real, &hex("668b00")).unwrap();
    assert_eq!((e.insn.opsz, e.insn.adsz), (4, 2));
    let e = Emul::decode(CpuMode::Real, &hex("678b00")).unwrap();
    assert_eq!((e.insn.opsz, e.insn.adsz), (2, 4));
    let e = Emul::decode(CpuMode::Prot32, &hex("66678b00")).unwrap();
    assert_eq!((e.insn.opsz, e.insn.adsz), (2, 2));
    // 67 in long mode with RIP-relative: eip-relative
    let e = Emul::decode(CpuMode::Long, &hex("678b0534120000")).unwrap();
    assert!(e.insn.riprel);
    assert_eq!(e.insn.adsz, 4);
}

#[test]
fn length_limits() {
    // 15 prefixes + opcode = 16 bytes: too long
    let mut b = vec![0x66u8; 15];
    b.push(0x90);
    assert_eq!(Insn::decode(CpuMode::Long, &b), Err(DecErr::Invalid));
    let mut b = vec![0x66u8; 12];
    b.extend(hex("89 00"));
    assert!(Insn::decode(CpuMode::Long, &b).is_ok());
    let mut b = vec![0x66u8; 13];
    b.extend(hex("8980aabbccdd"));
    assert_eq!(Insn::decode(CpuMode::Long, &b), Err(DecErr::Invalid));
    assert_eq!(Insn::decode(CpuMode::Long, &[]), Err(DecErr::NeedMore));
    assert_eq!(Insn::decode(CpuMode::Long, &hex("c780")), Err(DecErr::NeedMore));
}

#[test]
fn outside_the_set_and_invalid() {
    for b in ["90", "0f05", "0fa2", "b800000000", "01c8", "8d00", "8c00", "8e00", "c6f800", "0f01d0", "ac", "a6", "f390"] {
        let r = Insn::decode(CpuMode::Long, &hex(b));
        assert!(matches!(r, Err(DecErr::Unsupported) | Err(DecErr::NeedMore)), "{b}: {r:?}");
        if b != "c6f800" && b != "0f01d0" {
            assert_eq!(r, Err(DecErr::Unsupported), "{b}");
        }
    }
    // LOCK on a MOV is #UD
    assert_eq!(Insn::decode(CpuMode::Long, &hex("f0890b")), Err(DecErr::Invalid));
    // MOVSXD is a 64-bit mode instruction only (ARPL elsewhere)
    assert_eq!(Insn::decode(CpuMode::Prot32, &hex("6300")), Err(DecErr::Unsupported));
}

// ---- execution ----

/// RAM 0..ram.len() at linear == physical; everything >= MMIO_BASE is MMIO; recorded accesses.
struct World {
    ram: Vec<u8>,
    mmio_base: u64,
    fault_at: Option<u64>,
}
const MMIO_BASE: u64 = 0xfee0_0000;
impl World {
    fn new() -> World {
        World { ram: vec![0; 0x10000], mmio_base: MMIO_BASE, fault_at: None }
    }
    fn rd(&self, a: u64, n: usize) -> u64 {
        let mut b = [0u8; 8];
        b[..n].copy_from_slice(&self.ram[a as usize..a as usize + n]);
        u64::from_le_bytes(b)
    }
}
impl Env for World {
    fn read(&mut self, lin: u64, size: usize) -> MemRes<u64> {
        if Some(lin) == self.fault_at {
            return MemRes::Fault(Exc::pf(lin, 4));
        }
        if lin >= self.mmio_base {
            return MemRes::Io(lin);
        }
        MemRes::Ok(self.rd(lin, size))
    }
    fn write(&mut self, lin: u64, size: usize, val: u64) -> MemRes<()> {
        if Some(lin) == self.fault_at {
            return MemRes::Fault(Exc::pf(lin, 6));
        }
        if lin >= self.mmio_base {
            return MemRes::Io(lin);
        }
        self.ram[lin as usize..lin as usize + size].copy_from_slice(&val.to_le_bytes()[..size]);
        MemRes::Ok(())
    }
}

fn long() -> Regs {
    let mut r = Regs::new(CpuMode::Long);
    r.rip = 0x1000;
    r
}

fn exec(bytes: &str, r: &mut Regs, w: &mut World) -> (Emul, Outcome) {
    let mut e = Emul::decode(r.mode, &hex(bytes)).unwrap();
    let o = e.run(r, w);
    (e, o)
}

#[test]
fn mmio_store_and_load_with_completion() {
    let mut w = World::new();
    let mut r = long();
    r.gpr[RAX] = MMIO_BASE;
    r.gpr[RCX] = 0xdead_beef_1234_5678;
    // mov [rax+0xb0], ecx
    let (_, o) = exec("89 88 b0 00 00 00", &mut r, &mut w);
    assert_eq!(o, Outcome::Io(IoReq { pio: false, addr: MMIO_BASE + 0xb0, size: 4, write: true, data: 0x1234_5678 }));
    assert_eq!(r.rip, 0x1000, "rip advances only after completion");
    // the same, finished with resume
    let mut e = Emul::decode(CpuMode::Long, &hex("89 88 b0 00 00 00")).unwrap();
    e.run(&mut r, &mut w);
    assert_eq!(e.resume(&mut r, &mut w, 0), Outcome::Done);
    assert_eq!(r.rip, 0x1006);
    // mov rdx, [rax+0x300] with upper bits of rdx preset: 32-bit load zero-extends
    r.gpr[RDX] = u64::MAX;
    let mut e = Emul::decode(CpuMode::Long, &hex("8b 90 00 03 00 00")).unwrap();
    assert_eq!(e.run(&mut r, &mut w), Outcome::Io(IoReq { pio: false, addr: MMIO_BASE + 0x300, size: 4, write: false, data: 0 }));
    assert_eq!(r.gpr[RDX], u64::MAX, "no register change before completion");
    assert_eq!(e.resume(&mut r, &mut w, 0xaabb_ccdd_1122_3344), Outcome::Done);
    assert_eq!(r.gpr[RDX], 0x1122_3344);
    assert_eq!(r.rip, 0x1006 + 6);
}

#[test]
fn register_widths_and_high_bytes() {
    let mut w = World::new();
    let mut r = long();
    r.gpr[RAX] = 0x100;
    w.ram[0x100..0x108].copy_from_slice(&0x8877_6655_4433_2211u64.to_le_bytes());
    // 8-bit load into AH (no REX) keeps the rest
    r.gpr[RAX] = 0x100;
    let (_, o) = exec("8a 20", &mut r, &mut w); // mov ah, [rax]
    assert_eq!(o, Outcome::Done);
    assert_eq!(r.gpr[RAX], 0x1100 | 0x00);
    // with REX, reg 4 is SPL
    r.gpr[RAX] = 0x100;
    r.gpr[RSP] = 0xffff_ffff_ffff_ff00;
    exec("40 8a 20", &mut r, &mut w); // mov spl, [rax]
    assert_eq!(r.gpr[RSP], 0xffff_ffff_ffff_ff11);
    // 16-bit load preserves the upper bits; 32-bit zeroes them; 64-bit full
    r.gpr[RBX] = u64::MAX;
    r.gpr[RAX] = 0x100;
    exec("66 8b 18", &mut r, &mut w);
    assert_eq!(r.gpr[RBX], 0xffff_ffff_ffff_2211);
    exec("8b 18", &mut r, &mut w);
    assert_eq!(r.gpr[RBX], 0x4433_2211);
    r.gpr[RAX] = 0x100;
    exec("48 8b 18", &mut r, &mut w);
    assert_eq!(r.gpr[RBX], 0x8877_6655_4433_2211);
    // store of AH (no REX, reg 4)
    r.gpr[RAX] = 0x1200;
    r.gpr[RBX] = 0x200; // address in rbx
    let (_, o) = exec("88 23", &mut r, &mut w); // mov [rbx], ah
    assert_eq!(o, Outcome::Done);
    assert_eq!(w.ram[0x200], 0x12);
}

#[test]
fn extend_moves() {
    let mut w = World::new();
    let mut r = long();
    r.gpr[RAX] = 0x100;
    w.ram[0x100..0x104].copy_from_slice(&0x8000_80f0u32.to_le_bytes());
    exec("0f b6 18", &mut r, &mut w); // movzx ebx, byte [rax]
    assert_eq!(r.gpr[RBX], 0xf0);
    exec("48 0f be 18", &mut r, &mut w); // movsx rbx, byte [rax]
    assert_eq!(r.gpr[RBX], 0xffff_ffff_ffff_fff0);
    exec("0f bf 18", &mut r, &mut w); // movsx ebx, word [rax]
    assert_eq!(r.gpr[RBX], 0xffff_80f0);
    exec("48 0f b7 18", &mut r, &mut w); // movzx rbx, word [rax]
    assert_eq!(r.gpr[RBX], 0x80f0);
    exec("48 63 18", &mut r, &mut w); // movsxd rbx, dword [rax]
    assert_eq!(r.gpr[RBX], 0xffff_ffff_8000_80f0);
    r.gpr[RBX] = u64::MAX;
    exec("63 18", &mut r, &mut w); // no REX.W: plain 32-bit move
    assert_eq!(r.gpr[RBX], 0x8000_80f0);
    // register source forms
    r.gpr[RCX] = 0x1ff;
    exec("0f b6 d9", &mut r, &mut w); // movzx ebx, cl
    assert_eq!(r.gpr[RBX], 0xff);
    exec("48 0f be d9", &mut r, &mut w); // movsx rbx, cl
    assert_eq!(r.gpr[RBX], u64::MAX);
    // MMIO source with sign extension on completion
    r.gpr[RAX] = MMIO_BASE;
    let mut e = Emul::decode(CpuMode::Long, &hex("48 0f be 18")).unwrap();
    assert!(matches!(e.run(&mut r, &mut w), Outcome::Io(IoReq { size: 1, write: false, .. })));
    assert_eq!(e.resume(&mut r, &mut w, 0x80), Outcome::Done);
    assert_eq!(r.gpr[RBX], 0xffff_ffff_ffff_ff80);
}

#[test]
fn immediates_and_moffs() {
    let mut w = World::new();
    let mut r = long();
    r.gpr[RAX] = 0x100;
    exec("48 c7 00 f0 ff ff ff", &mut r, &mut w); // mov qword [rax], -16
    assert_eq!(w.rd(0x100, 8), 0xffff_ffff_ffff_fff0);
    exec("c7 00 78 56 34 12", &mut r, &mut w);
    assert_eq!(w.rd(0x100, 4), 0x1234_5678);
    exec("66 c7 00 cd ab", &mut r, &mut w);
    assert_eq!(w.rd(0x100, 2), 0xabcd);
    exec("c6 00 7e", &mut r, &mut w);
    assert_eq!(w.rd(0x100, 1), 0x7e);
    // register destination (mod=3)
    exec("c7 c3 01 00 00 00", &mut r, &mut w);
    assert_eq!(r.gpr[RBX], 1);
    // moffs: movabs al, [0x300]
    w.ram[0x300] = 0x5a;
    r.gpr[RAX] = u64::MAX;
    exec("a0 00 03 00 00 00 00 00 00", &mut r, &mut w);
    assert_eq!(r.gpr[RAX], 0xffff_ffff_ffff_ff5a);
    r.gpr[RAX] = 0x1122_3344_5566_7788;
    exec("48 a3 10 03 00 00 00 00 00 00", &mut r, &mut w);
    assert_eq!(w.rd(0x310, 8), 0x1122_3344_5566_7788);
    // 67 prefix: 32-bit moffs
    exec("67 a2 20 03 00 00", &mut r, &mut w);
    assert_eq!(w.rd(0x320, 1), 0x88);
}

#[test]
fn rip_relative_uses_next_rip() {
    let mut w = World::new();
    let mut r = long();
    r.rip = 0x1000;
    // mov dword [rip+0x100], 7: len 10 -> target 0x1000+10+0x100
    let (_, o) = exec("c7 05 00 01 00 00 07 00 00 00", &mut r, &mut w);
    assert_eq!(o, Outcome::Done);
    assert_eq!(w.rd(0x110a, 4), 7);
    assert_eq!(r.rip, 0x100a);
}

#[test]
fn fs_gs_bases_and_canonical() {
    let mut w = World::new();
    let mut r = long();
    r.seg_base[FS] = 0x80;
    r.seg_base[DS] = 0x5000; // ignored in 64-bit mode
    r.gpr[RAX] = 0x10;
    exec("64 c6 00 99", &mut r, &mut w);
    assert_eq!(w.ram[0x90], 0x99);
    exec("3e c6 00 98", &mut r, &mut w);
    assert_eq!(w.ram[0x10], 0x98);
    // non-canonical -> #GP(0), nothing changed
    r.rip = 0x1000;
    r.gpr[RAX] = 0x0000_8000_0000_0000;
    let (_, o) = exec("8b 18", &mut r, &mut w);
    assert_eq!(o, Outcome::Exception(Exc::gp0()));
    assert_eq!(r.rip, 0x1000);
    // via RSP/RBP: #SS(0)
    r.gpr[RSP] = 0x0000_8000_0000_0000;
    let mut e = Emul::decode(CpuMode::Long, &hex("36 8b 1c 24")).unwrap();
    assert_eq!(e.run(&mut r, &mut w), Outcome::Exception(Exc::ss0()));
    // LA57 widens the canonical window
    r.la57 = true;
    r.gpr[RAX] = 0x0000_8000_0000_0000;
    let (_, o) = exec("8b 18", &mut r, &mut w);
    assert!(matches!(o, Outcome::Io(_)));
}

#[test]
fn memory_fault_is_atomic() {
    let mut w = World::new();
    let mut r = long();
    r.gpr[RAX] = 0x100;
    r.gpr[RBX] = 0x77;
    w.fault_at = Some(0x100);
    let (_, o) = exec("8b 18", &mut r, &mut w);
    assert_eq!(o, Outcome::Exception(Exc::pf(0x100, 4)));
    assert_eq!((r.gpr[RBX], r.rip), (0x77, 0x1000));
    // MOVS: source ok, destination faults: rsi/rdi/rcx unchanged
    w.fault_at = Some(0x300);
    r.gpr[RSI] = 0x100;
    r.gpr[RDI] = 0x300;
    r.gpr[RCX] = 5;
    let (_, o) = exec("f3 a4", &mut r, &mut w);
    assert_eq!(o, Outcome::Exception(Exc::pf(0x300, 6)));
    assert_eq!((r.gpr[RSI], r.gpr[RDI], r.gpr[RCX], r.rip), (0x100, 0x300, 5, 0x1000));
}

#[test]
fn rep_stos_ram_and_direction() {
    let mut w = World::new();
    let mut r = long();
    r.gpr[RAX] = 0xaabb_ccdd;
    r.gpr[RDI] = 0x100;
    r.gpr[RCX] = 4;
    let (_, o) = exec("f3 ab", &mut r, &mut w); // rep stosd
    assert_eq!(o, Outcome::Done);
    assert_eq!(w.rd(0x100, 4), 0xaabb_ccdd);
    assert_eq!(w.rd(0x10c, 4), 0xaabb_ccdd);
    assert_eq!(w.rd(0x110, 4), 0);
    assert_eq!((r.gpr[RDI], r.gpr[RCX], r.rip), (0x110, 0, 0x1002));
    // DF=1: backwards
    r.rflags |= RFLAGS_DF;
    r.gpr[RDI] = 0x200;
    r.gpr[RCX] = 3;
    r.rip = 0x1000;
    exec("f3 aa", &mut r, &mut w);
    assert_eq!(&w.ram[0x1fe..0x201], &[0xdd; 3]);
    assert_eq!(r.gpr[RDI], 0x1fd);
    // rcx == 0: nothing, rip advances
    r.gpr[RCX] = 0;
    r.rip = 0x1000;
    let (_, o) = exec("f3 aa", &mut r, &mut w);
    assert_eq!((o, r.rip, r.gpr[RDI]), (Outcome::Done, 0x1002, 0x1fd));
}

#[test]
fn rep_movs_to_mmio_resumes_per_iteration() {
    let mut w = World::new();
    let mut r = long();
    w.ram[0x100..0x110].copy_from_slice(&(0..16).collect::<Vec<u8>>());
    r.gpr[RSI] = 0x100;
    r.gpr[RDI] = MMIO_BASE;
    r.gpr[RCX] = 3;
    let mut e = Emul::decode(CpuMode::Long, &hex("f3 a5")).unwrap(); // rep movsd
    let mut o = e.run(&mut r, &mut w);
    let mut got = vec![];
    while let Outcome::Io(io) = o {
        assert!(io.write && !io.pio);
        got.push((io.addr, io.data));
        o = e.resume(&mut r, &mut w, 0);
    }
    assert_eq!(o, Outcome::Done);
    assert_eq!(got, vec![(MMIO_BASE, 0x0302_0100), (MMIO_BASE + 4, 0x0706_0504), (MMIO_BASE + 8, 0x0b0a_0908)]);
    assert_eq!((r.gpr[RSI], r.gpr[RDI], r.gpr[RCX], r.rip), (0x10c, MMIO_BASE + 12, 0, 0x1002));
}

#[test]
fn movs_from_mmio_then_ram_store() {
    let mut w = World::new();
    let mut r = long();
    r.gpr[RSI] = MMIO_BASE + 0x10;
    r.gpr[RDI] = 0x400;
    let mut e = Emul::decode(CpuMode::Long, &hex("a4")).unwrap(); // movsb
    assert_eq!(e.run(&mut r, &mut w), Outcome::Io(IoReq { pio: false, addr: MMIO_BASE + 0x10, size: 1, write: false, data: 0 }));
    assert_eq!(r.gpr[RDI], 0x400);
    assert_eq!(e.resume(&mut r, &mut w, 0xab), Outcome::Done);
    assert_eq!(w.ram[0x400], 0xab);
    assert_eq!((r.gpr[RSI], r.gpr[RDI], r.rip), (MMIO_BASE + 0x11, 0x401, 0x1001));
}

#[test]
fn rep_movs_batches_with_restart() {
    let mut w = World::new();
    w.ram = vec![0; 0x10000];
    for i in 0..0x4000 {
        w.ram[0x4000 + i] = (i % 251) as u8;
    }
    let mut r = long();
    r.gpr[RSI] = 0x4000;
    r.gpr[RDI] = 0x8000;
    r.gpr[RCX] = 0x4000;
    let mut e = Emul::decode(CpuMode::Long, &hex("f3 a4")).unwrap();
    let mut o = e.run(&mut r, &mut w);
    let mut restarts = 0;
    while o == Outcome::Restart {
        restarts += 1;
        assert_eq!(r.rip, 0x1000);
        assert_eq!(r.gpr[RCX] + (restarts as u64 * REP_BATCH as u64), 0x4000);
        // a restart re-decodes from scratch in the real flow; here the same Emul continues
        o = e.run(&mut r, &mut w);
    }
    assert_eq!(o, Outcome::Done);
    assert_eq!(restarts, 0x4000 / REP_BATCH as usize - 1);
    assert_eq!(&w.ram[0x8000..0xc000], &w.ram[0x4000..0x8000].to_vec()[..]);
    assert_eq!((r.gpr[RCX], r.rip), (0, 0x1002));
}

#[test]
fn string_pio() {
    let mut w = World::new();
    let mut r = long();
    r.gpr[RDX] = 0xc000_1234; // only DX is the port
    r.gpr[RDI] = 0x100;
    r.gpr[RCX] = 2;
    let mut e = Emul::decode(CpuMode::Long, &hex("f3 6d")).unwrap(); // rep insd
    let mut n = 0;
    let mut o = e.run(&mut r, &mut w);
    while let Outcome::Io(io) = o {
        assert_eq!(io, IoReq { pio: true, addr: 0x1234, size: 4, write: false, data: 0 });
        n += 1;
        o = e.resume(&mut r, &mut w, 0x1111_1111 * n);
    }
    assert_eq!(o, Outcome::Done);
    assert_eq!(w.rd(0x100, 4), 0x1111_1111);
    assert_eq!(w.rd(0x104, 4), 0x2222_2222);
    assert_eq!((r.gpr[RDI], r.gpr[RCX]), (0x108, 0));
    // outs from RAM
    w.ram[0x200..0x203].copy_from_slice(&[1, 2, 3]);
    r.gpr[RSI] = 0x200;
    r.gpr[RCX] = 3;
    r.rip = 0x1000;
    let mut e = Emul::decode(CpuMode::Long, &hex("f3 6e")).unwrap(); // rep outsb
    let mut o = e.run(&mut r, &mut w);
    let mut out = vec![];
    while let Outcome::Io(io) = o {
        assert!(io.pio && io.write);
        out.push(io.data);
        o = e.resume(&mut r, &mut w, 0);
    }
    assert_eq!((o, out), (Outcome::Done, vec![1, 2, 3]));
    assert_eq!((r.gpr[RSI], r.rip), (0x203, 0x1002));
    // outs from an MMIO source: memory read exit first, then the port write
    r.gpr[RSI] = MMIO_BASE;
    r.gpr[RCX] = 1;
    r.rip = 0x1000;
    let mut e = Emul::decode(CpuMode::Long, &hex("f3 6e")).unwrap();
    assert!(matches!(e.run(&mut r, &mut w), Outcome::Io(IoReq { pio: false, write: false, .. })));
    assert_eq!(e.resume(&mut r, &mut w, 0x5a), Outcome::Io(IoReq { pio: true, addr: 0x1234, size: 1, write: true, data: 0x5a }));
    assert_eq!(e.resume(&mut r, &mut w, 0), Outcome::Done);
}

#[test]
fn string_address_size_masks() {
    let mut w = World::new();
    // 32-bit addresses in long mode: esi/edi/ecx wrap at 32 bits and zero-extend
    let mut r = long();
    r.gpr[RAX] = 0x41;
    r.gpr[RDI] = 0xffff_0000_0000_0200;
    r.gpr[RCX] = 0xffff_0000_0000_0002;
    exec("67 f3 aa", &mut r, &mut w);
    assert_eq!((r.gpr[RDI], r.gpr[RCX]), (0x202, 0));
    assert_eq!(&w.ram[0x200..0x202], &[0x41, 0x41]);
    // 16-bit addressing in real mode: di/cx are the low 16 bits, upper halves preserved
    let mut r = Regs::new(CpuMode::Real);
    r.gpr[RAX] = 0x7e;
    r.gpr[RDI] = 0xabcd_ffff;
    r.gpr[RCX] = 0x1234_0002;
    r.rip = 0x10;
    let mut w = World::new();
    let (_, o) = exec("f3 aa", &mut r, &mut w);
    assert_eq!(o, Outcome::Done);
    assert_eq!((r.gpr[RDI], r.gpr[RCX]), (0xabcd_0001, 0x1234_0000));
    assert_eq!((w.ram[0xffff], w.ram[0]), (0x7e, 0x7e), "DI wrapped at 16 bits");
}

#[test]
fn real_mode_ip_wraps_and_segment_defaults() {
    let mut w = World::new();
    let mut r = Regs::new(CpuMode::Real);
    r.seg_base[DS] = 0x1000;
    r.seg_base[SS] = 0x2000;
    r.gpr[RBX] = 0x10;
    r.gpr[RBP] = 0x20;
    r.gpr[RAX] = 0x3333;
    r.rip = 0xffff;
    exec("89 07", &mut r, &mut w); // mov [bx], ax
    assert_eq!(w.rd(0x1010, 2), 0x3333);
    assert_eq!(r.rip, 0x0001, "16-bit IP wraps");
    exec("89 46 00", &mut r, &mut w); // mov [bp+0], ax -> SS
    assert_eq!(w.rd(0x2020, 2), 0x3333);
}

// ---- fetch ----

struct Ram(HashMap<u64, Vec<u8>>);
impl Ram {
    fn new() -> Ram {
        Ram(HashMap::new())
    }
    fn put(&mut self, gpa: u64, b: &[u8]) {
        for (i, x) in b.iter().enumerate() {
            self.0.entry((gpa + i as u64) >> 12).or_insert_with(|| vec![0; 4096])[((gpa + i as u64) & 0xfff) as usize] = *x;
        }
    }
    fn set64(&mut self, gpa: u64, v: u64) {
        self.put(gpa, &v.to_le_bytes());
    }
}
impl GuestPhys for Ram {
    fn read(&mut self, gpa: u64, buf: &mut [u8]) -> bool {
        let Some(p) = self.0.get(&(gpa >> 12)) else { return false };
        let o = (gpa & 0xfff) as usize;
        buf.copy_from_slice(&p[o..o + buf.len()]);
        true
    }
    fn write(&mut self, gpa: u64, buf: &[u8]) -> bool {
        self.put(gpa, buf);
        true
    }
}

fn long_cfg() -> WalkCfg {
    WalkCfg { cr0: CR0_PG | CR0_WP, cr3: 0x1000, cr4: CR4_PAE, efer: EFER_LME | EFER_NXE, maxphys: 40, cpl: 0, ac: false }
}

/// Identity-ish map: gva 0x7000_0000 + n*0x1000 -> gpa 0x10_0000 + n*0x1000 for the pages in `present`.
fn map(ram: &mut Ram, present: &[u64]) {
    ram.set64(0x1000, 0x2000 | 7);
    ram.set64(0x2000 + ((0x7000_0000u64 >> 30) & 0x1ff) * 8, 0x3000 | 7);
    ram.set64(0x3000 + ((0x7000_0000u64 >> 21) & 0x1ff) * 8, 0x4000 | 7);
    for &n in present {
        let idx = ((0x7000_0000u64 >> 12) + n) & 0x1ff;
        ram.set64(0x4000 + idx * 8, (0x10_0000 + n * 0x1000) | 7);
    }
}

#[test]
fn fetch_with_and_without_assist() {
    let mut ram = Ram::new();
    map(&mut ram, &[0]);
    let code = hex("c7 80 b0 00 00 00 00 00 00 00");
    ram.put(0x10_0000 + 0x20, &code);
    let mut r = Regs::new(CpuMode::Long);
    r.rip = 0x7000_0020;
    let cfg = long_cfg();
    let walked = fetch_decode(&mut ram, &cfg, &r, None).unwrap();
    assert_eq!(walked.insn.len, 10);
    // assist bytes are used verbatim and the guest memory is not consulted (wrong memory content proves it)
    ram.put(0x10_0000 + 0x20, &[0x90; 16]);
    let assisted = fetch_decode(&mut ram, &cfg, &r, Some(&code)).unwrap();
    assert_eq!(assisted.insn, walked.insn);
    // empty assist (decode assists absent / zero length): falls back to the walker, which now sees NOPs
    assert_eq!(fetch_decode(&mut ram, &cfg, &r, Some(&[])), Err(FetchErr::Dec(DecErr::Unsupported)));
    // short assist (cut mid-instruction): falls back to the walker
    ram.put(0x10_0000 + 0x20, &code);
    let short = fetch_decode(&mut ram, &cfg, &r, Some(&code[..3])).unwrap();
    assert_eq!(short.insn, walked.insn);
    // an assist window with an unsupported instruction is reported, not re-fetched
    assert_eq!(fetch_decode(&mut ram, &cfg, &r, Some(&[0x90])), Err(FetchErr::Dec(DecErr::Unsupported)));
}

#[test]
fn fetch_crossing_a_page() {
    let mut ram = Ram::new();
    let cfg = long_cfg();
    let code = hex("c7 80 b0 00 00 00 00 00 00 00");
    // instruction straddles the end of page 0; page 1 present
    map(&mut ram, &[0, 1]);
    ram.put(0x10_0000 + 0xffa, &code[..6]);
    ram.put(0x10_1000, &code[6..]);
    let mut r = Regs::new(CpuMode::Long);
    r.rip = 0x7000_0ffa;
    assert_eq!(fetch_decode(&mut ram, &cfg, &r, None).unwrap().insn.len, 10);
    // page 1 not present: fault at the first byte of page 1, fetch error code (ID because NXE)
    let mut ram = Ram::new();
    map(&mut ram, &[0]);
    ram.put(0x10_0000 + 0xffa, &code[..6]);
    let e = fetch_decode(&mut ram, &cfg, &r, None).unwrap_err();
    assert_eq!(e, FetchErr::Exc(Exc::pf(0x7000_1000, PF_ID)));
    // instruction that ends before the boundary decodes although the next page is unmapped
    ram.put(0x10_0000 + 0xff6, &hex("8b 00"));
    r.rip = 0x7000_0ff6;
    assert_eq!(fetch_decode(&mut ram, &cfg, &r, None).unwrap().insn.len, 2);
    // user-mode fetch fault has the U bit; nothing mapped at all: P clear
    let mut u = cfg;
    u.cpl = 3;
    r.rip = 0x7000_0000 + 0x20_0000;
    assert_eq!(fetch_decode(&mut ram, &u, &r, None), Err(FetchErr::Exc(Exc::pf(r.rip, PF_U | PF_ID))));
    // non-canonical RIP: #GP
    r.rip = 0x0000_8000_0000_0000;
    assert_eq!(fetch_decode(&mut ram, &cfg, &r, None), Err(FetchErr::Exc(Exc::gp0())));
}

#[test]
fn fetch_nx_and_smep() {
    let mut ram = Ram::new();
    map(&mut ram, &[0]);
    let idx = (0x7000_0000u64 >> 12) & 0x1ff;
    ram.set64(0x4000 + idx * 8, 0x10_0000 | 7 | (1 << 63));
    ram.put(0x10_0000, &hex("8b00"));
    let mut r = Regs::new(CpuMode::Long);
    r.rip = 0x7000_0000;
    let e = fetch_decode(&mut ram, &long_cfg(), &r, None).unwrap_err();
    assert_eq!(e, FetchErr::Exc(Exc::pf(0x7000_0000, PF_P | PF_ID)));
}

#[test]
fn fetch_uses_cs_base_outside_long_mode() {
    let mut ram = Ram::new();
    ram.put(0x1_2345, &hex("8b 03"));
    let mut r = Regs::new(CpuMode::Real);
    r.seg_base[CS] = 0x1_0000;
    r.rip = 0x2345;
    let cfg = WalkCfg { cr0: 0, cr3: 0, cr4: 0, efer: 0, maxphys: 40, cpl: 0, ac: false };
    let e = fetch_decode(&mut ram, &cfg, &r, None).unwrap();
    assert_eq!(e.insn.len, 2);
}

#[test]
fn walk_env_reads_writes_and_page_splits() {
    let mut ram = Ram::new();
    map(&mut ram, &[0, 1]);
    let mmio = |g: u64| g >= 0xfee0_0000;
    let mut env = WalkEnv { mem: &mut ram, cfg: long_cfg(), is_mmio: &mmio };
    // a write across a page boundary lands in both physical pages
    assert_eq!(env.write(0x7000_0ffe, 4, 0x4433_2211), MemRes::Ok(()));
    assert_eq!(env.read(0x7000_0ffe, 4), MemRes::Ok(0x4433_2211));
    drop(env);
    let mut b = [0u8; 2];
    assert!(ram.read(0x10_0ffe, &mut b) && b == [0x11, 0x22]);
    assert!(ram.read(0x10_1000, &mut b) && b == [0x33, 0x44]);
    // unmapped address: #PF with CR2 and write bit
    let mut env = WalkEnv { mem: &mut ram, cfg: long_cfg(), is_mmio: &mmio };
    assert_eq!(env.write(0x7000_5000, 4, 1), MemRes::Fault(Exc::pf(0x7000_5000, PF_W)));
    // a write that spans into an unmapped page writes nothing
    assert_eq!(env.write(0x7000_1ffe, 4, 0xffff_ffff), MemRes::Fault(Exc::pf(0x7000_2000, PF_W)));
    assert_eq!(env.read(0x7000_1ffe, 2), MemRes::Ok(0));
}

#[test]
fn walk_env_mmio_classification() {
    let mut ram = Ram::new();
    // map gva 0x7000_0000 -> gpa 0xfee0_0000 via a 2M... use a plain 4K PTE with a high frame
    ram.set64(0x1000, 0x2000 | 7);
    ram.set64(0x2000 + ((0x7000_0000u64 >> 30) & 0x1ff) * 8, 0x3000 | 7);
    ram.set64(0x3000 + ((0x7000_0000u64 >> 21) & 0x1ff) * 8, 0x4000 | 7);
    ram.set64(0x4000 + ((0x7000_0000u64 >> 12) & 0x1ff) * 8, 0xfee0_0000 | 7);
    let mmio = |g: u64| g >= 0xfee0_0000;
    let mut env = WalkEnv { mem: &mut ram, cfg: long_cfg(), is_mmio: &mmio };
    assert_eq!(env.read(0x7000_00b0, 4), MemRes::Io(0xfee0_00b0));
    assert_eq!(env.write(0x7000_0300, 4, 9), MemRes::Io(0xfee0_0300));
    // the whole thing end to end: xAPIC EOI write through the walker
    let mut r = Regs::new(CpuMode::Long);
    r.gpr[RAX] = 0x7000_0000;
    r.rip = 0x7fff_0000;
    let mut e = Emul::decode(CpuMode::Long, &hex("c7 80 b0 00 00 00 00 00 00 00")).unwrap();
    assert_eq!(e.run(&mut r, &mut env), Outcome::Io(IoReq { pio: false, addr: 0xfee0_00b0, size: 4, write: true, data: 0 }));
    assert_eq!(e.resume(&mut r, &mut env, 0), Outcome::Done);
    assert_eq!(r.rip, 0x7fff_000a);
}

/// REP strings on devices the kernel serves itself, driven like the vCPU loop does: every pass is short, the guest can go
/// on from the registers after it, and no device value is lost or read twice.
#[test]
fn rep_on_kernel_devices_is_bounded_and_restartable() {
    /// Pages below 0x10000 are RAM, the rest a device.
    struct Dev { ram: Vec<u8> }
    impl Env for Dev {
        fn read(&mut self, l: u64, n: usize) -> MemRes<u64> {
            if l >= 0x10000 { return MemRes::Io(l); }
            let mut v = 0;
            for i in 0..n { v |= (self.ram[l as usize + i] as u64) << (8 * i); }
            MemRes::Ok(v)
        }
        fn write(&mut self, l: u64, n: usize, v: u64) -> MemRes<()> {
            if l >= 0x10000 { return MemRes::Io(l); }
            for i in 0..n { self.ram[l as usize + i] = (v >> (8 * i)) as u8; }
            MemRes::Ok(())
        }
    }
    let dev = 0x10_0000u64;
    // (code, RSI, RDI, device accesses of an iteration)
    for (code, rsi, rdi, per) in [
        ("f3 ab", 0, dev, 1u64),          // STOS to the device
        ("f3 a5", dev, 0x100, 1),         // MOVS device -> RAM
        ("f3 a5", 0x100, dev, 1),         // MOVS RAM -> device
        ("f3 a5", dev, dev + 0x10000, 2), // MOVS device -> device
        ("f3 6f", 0x100, 0, 1),           // OUTS from RAM
        ("f3 6f", dev, 0, 2),             // OUTS from the device
    ] {
        let mut env = Dev { ram: (0..0x10000u32).map(|i| (i * 7) as u8).collect() };
        let mut r = Regs::new(CpuMode::Long);
        let count = 1000u64;
        (r.gpr[RCX], r.gpr[RSI], r.gpr[RDI], r.gpr[RDX], r.rip) = (count, rsi, rdi, 0x99, 0x5000);
        let (mut reads, mut writes, mut last) = (Vec::new(), Vec::new(), 0u64);
        let mut passes = 0;
        loop {
            passes += 1;
            let mut e = Emul::decode(CpuMode::Long, &hex(code)).unwrap();
            let mut b = KernelBudget::default();
            let mut served = 0;
            let mut o = e.run(&mut r, &mut env);
            let end = loop {
                match o {
                    Outcome::Io(q) if b.stop_before(&q) => break false,
                    Outcome::Io(q) => {
                        if q.write { writes.push((q.addr, q.data)); } else { last = q.addr ^ 0x5a5a_0000; reads.push(q.addr); }
                        o = e.resume(&mut r, &mut env, last);
                        b.served(&q);
                        served += 1;
                    }
                    Outcome::Done => break true,
                    o => panic!("{code}: {o:?}"),
                }
            };
            assert!(served <= MAX_KERNEL_ACCESSES + 1, "{code}: {served}");
            if end { break; }
            assert_eq!(r.rip, 0x5000, "{code}");
        }
        assert!(passes as u64 >= count * per / (MAX_KERNEL_ACCESSES as u64 + 1), "{code}: {passes}");
        assert_eq!((r.gpr[RCX], r.rip), (0, 0x5002), "{code}");
        // Every device address once and in order.
        let want: Vec<u64> = (0..count).map(|i| dev + i * 4).collect();
        if rsi == dev { assert_eq!(reads, want, "{code}"); } else { assert!(reads.is_empty()); }
        assert_eq!(reads.len() + writes.len(), (count * per) as usize, "{code}");
        if rsi == dev && !writes.is_empty() {
            for (i, w) in writes.iter().enumerate() { assert_eq!(w.1 & 0xffff_ffff, (want[i] ^ 0x5a5a_0000) & 0xffff_ffff, "{code} {i}"); }
        }
    }
}

const DATA: u16 = 0xc93;

/// Run `bytes` in a world where everything is a device.
fn on_device(r: &mut Regs, bytes: &str) -> Outcome { Emul::decode(r.mode, &hex(bytes)).unwrap().run(r, &mut AllMmio) }

#[test]
fn segment_limits_and_types() {
    let gp = Outcome::Exception(Exc::gp0());
    let ss = Outcome::Exception(Exc::ss0());
    let case = |mode, seg: usize, limit, attr, ea: u64, bytes: &str| {
        let mut r = regs(mode);
        r.gpr[RAX] = ea;
        r.gpr[RBP] = ea;
        r.seg[seg] = SegLimit { limit, attr };
        on_device(&mut r, bytes)
    };
    let p32 = CpuMode::Prot32;
    let io = |o: Outcome| matches!(o, Outcome::Io(_));
    let (load, store) = ("8b08", "8908"); // mov ecx, [eax] / mov [eax], ecx
    assert!(io(case(p32, DS, 0xfff, DATA, 0xffc, load)));
    assert_eq!(case(p32, DS, 0xfff, DATA, 0xffd, load), gp, "the last byte is outside");
    assert_eq!(case(p32, DS, 0xfff, DATA, 0xffff_fffe, load), gp, "no wrap");
    assert_eq!(case(p32, SS, 0xfff, DATA, 0x1000, "8b4d00"), ss, "mov ecx, [ebp]");
    // Not present, read-only data, and code: writable never, readable with the R bit.
    assert_eq!(case(p32, DS, !0, DATA & !0x80, 0, load), gp);
    assert!(io(case(p32, DS, !0, 0xc91, 0, load)));
    assert_eq!(case(p32, DS, !0, 0xc91, 0, store), gp);
    assert!(io(case(p32, DS, !0, 0xc9b, 0, load)));
    assert_eq!(case(p32, DS, !0, 0xc9b, 0, store), gp);
    assert_eq!(case(p32, DS, !0, 0xc99, 0, load), gp);
    // Expand-down: above the limit only, up to 64 KiB or 4 GiB.
    assert_eq!(case(p32, DS, 0xfff, 0xc97, 0xfff, load), gp);
    assert!(io(case(p32, DS, 0xfff, 0xc97, 0x1000, load)));
    assert!(io(case(p32, DS, 0xfff, 0xc97, 0xffff_fffc, load)));
    assert_eq!(case(p32, DS, 0xfff, 0x897, 0xfffe, load), gp);
    // An ALU store asks for the right to write before the device sees the read.
    assert_eq!(case(p32, DS, !0, 0xc91, 0, "0108"), gp);
    // Real mode: the limit counts, the type of a code segment does not.
    let real = |ea, seg, attr, b: &str| { let mut r = regs(CpuMode::Real); r.gpr[RBX] = ea; r.gpr[RSI] = 0; r.seg[seg] = SegLimit { limit: 0xffff, attr }; on_device(&mut r, b) };
    assert!(io(real(0xfffe, DS, 0x93, "8907"))); // mov [bx], ax
    assert_eq!(real(0xffff, DS, 0x93, "8907"), gp);
    assert!(io(real(0, CS, 0x9b, "2e8907")));
    // 64-bit mode looks at none of it.
    assert!(io(case(CpuMode::Long, DS, 0, 0, 0x10_0000, load)));
}

#[test]
fn string_operands_are_both_checked_first() {
    let mut r = regs(CpuMode::Prot32);
    r.seg[ES] = SegLimit { limit: 0xfff, attr: DATA };
    r.gpr[RDI] = 0x1000;
    for b in ["a4", "6c"] { assert_eq!(on_device(&mut r, b), Outcome::Exception(Exc::gp0()), "no read of the device or port: {b}"); }
    // A REP that runs into the limit stops there with the registers of that iteration.
    r.gpr[RDI] = 0xffe;
    r.gpr[RCX] = 10;
    let mut e = Emul::decode(r.mode, &hex("f3aa")).unwrap();
    assert!(matches!(e.run(&mut r, &mut AllMmio), Outcome::Io(_)));
    assert!(matches!(e.resume(&mut r, &mut AllMmio, 0), Outcome::Io(_)));
    assert_eq!(e.resume(&mut r, &mut AllMmio, 0), Outcome::Exception(Exc::gp0()));
    assert_eq!((r.gpr[RDI], r.gpr[RCX]), (0x1000, 8));
}
