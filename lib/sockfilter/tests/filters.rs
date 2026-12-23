//! Programs printed by `tcpdump -y EN10MB -ddd <expression>`, run over hand-made frames.
use sockfilter::{check, run, Insn, Packet};

fn prog(s: &str) -> Vec<Insn> {
    let n: Vec<u32> = s.split_whitespace().map(|x| x.parse().unwrap()).collect();
    let p: Vec<Insn> = n[1..].chunks(4).map(|c| Insn { code: c[0] as u16, jt: c[1] as u8, jf: c[2] as u8, k: c[3] }).collect();
    assert_eq!(p.len(), n[0] as usize);
    p
}
fn i(code: u16, jt: u8, jf: u8, k: u32) -> Insn { Insn { code, jt, jf, k } }
const RET_A: Insn = Insn { code: 0x16, jt: 0, jf: 0, k: 0 };

const ARP: &str = "4 40 0 0 12 21 0 1 2054 6 0 0 262144 6 0 0 0";
const UDP67: &str = "20 40 0 0 12 21 0 6 34525 48 0 0 20 21 0 15 17 40 0 0 54 21 12 0 67 40 0 0 56 21 10 11 67 21 0 10 2048 48 0 0 23 21 0 8 17 40 0 0 20 69 6 0 8191 177 0 0 14 72 0 0 14 21 2 0 67 72 0 0 16 21 0 1 67 6 0 0 262144 6 0 0 0";
const HOST: &str = "14 40 0 0 12 21 0 4 2048 32 0 0 26 21 8 0 167772161 32 0 0 30 21 6 7 167772161 21 1 0 2054 21 0 5 32821 32 0 0 28 21 2 0 167772161 32 0 0 38 21 0 1 167772161 6 0 0 262144 6 0 0 0";
const VLAN5: &str = "9 40 0 0 12 21 2 0 33024 21 1 0 34984 21 0 4 37120 40 0 0 14 84 0 0 4095 21 0 1 5 6 0 0 262144 6 0 0 0";
const SYN: &str = "11 40 0 0 12 21 0 8 2048 48 0 0 23 21 0 6 6 40 0 0 20 69 4 0 8191 177 0 0 14 80 0 0 27 69 0 1 2 6 0 0 262144 6 0 0 0";

fn eth(ty: u16) -> Vec<u8> { let mut f = vec![0xff; 6]; f.extend([2, 0, 0, 0, 0, 9]); f.extend(ty.to_be_bytes()); f }
/// An IPv4 packet with `opt` words of options.
fn ip(proto: u8, src: [u8; 4], dst: [u8; 4], opt: u8, l4: &[u8]) -> Vec<u8> {
    let ihl = 20 + 4 * opt as usize;
    let mut p = vec![0u8; ihl];
    p[0] = 0x45 + opt;
    p[2..4].copy_from_slice(&((ihl + l4.len()) as u16).to_be_bytes());
    p[8] = 64; p[9] = proto;
    p[12..16].copy_from_slice(&src); p[16..20].copy_from_slice(&dst);
    p.extend(l4);
    p
}
fn udp(sp: u16, dp: u16) -> Vec<u8> { [&sp.to_be_bytes()[..], &dp.to_be_bytes(), &[0, 12, 0, 0, 1, 2, 3, 4]].concat() }
fn on(p: &str, ll: &[u8], net: &[u8]) -> u32 { let p = prog(p); assert!(check(&p)); run(&p, &Packet { ll, net, from_ll: true, ..Default::default() }) }

#[test]
fn tcpdump_programs() {
    let (e4, ea) = (eth(0x0800), eth(0x0806));
    assert_eq!(on(ARP, &ea, &[0; 28]), 262144);
    assert_eq!(on(ARP, &e4, &[0; 28]), 0);
    for opt in [0, 3] {
        assert_eq!(on(UDP67, &e4, &ip(17, [0; 4], [255; 4], opt, &udp(68, 67))), 262144);
        assert_eq!(on(UDP67, &e4, &ip(17, [0; 4], [255; 4], opt, &udp(68, 66))), 0);
    }
    assert_eq!(on(UDP67, &e4, &ip(6, [0; 4], [255; 4], 0, &udp(68, 67))), 0);
    assert_eq!(on(HOST, &e4, &ip(1, [10, 0, 0, 1], [10, 0, 0, 2], 0, &[])), 262144);
    assert_eq!(on(HOST, &e4, &ip(1, [10, 0, 0, 3], [10, 0, 0, 2], 0, &[])), 0);
    assert_eq!(on(VLAN5, &eth(0x8100), &[0x20, 5, 8, 0]), 262144);
    assert_eq!(on(VLAN5, &eth(0x8100), &[0x20, 6, 8, 0]), 0);
    let mut tcp = vec![0u8; 20];
    tcp[13] = 2;
    assert_eq!(on(SYN, &e4, &ip(6, [0; 4], [0; 4], 1, &tcp)), 262144);
    tcp[13] = 16;
    assert_eq!(on(SYN, &e4, &ip(6, [0; 4], [0; 4], 1, &tcp)), 0);
}

#[test]
fn a_load_past_the_end_drops() {
    assert_eq!(on(UDP67, &eth(0x0800), &ip(17, [0; 4], [0; 4], 0, &udp(1, 67))[..23]), 0);
    assert_eq!(on(ARP, &[1, 2, 3], &[]), 0);
    let p = [i(0x20, 0, 0, 11), RET_A];
    let net = [1, 2, 3, 4];
    // Across the end of the link header.
    assert_eq!(run(&p, &Packet { ll: &[9; 14], net: &net, from_ll: true, ..Default::default() }), 0x09090901);
    // An offset that wraps with X.
    let p = [i(0x01, 0, 0, u32::MAX), i(0x50, 0, 0, 1), RET_A];
    assert_eq!(run(&p, &Packet { ll: &[7; 14], net: &net, from_ll: true, ..Default::default() }), 7);
}

#[test]
fn offsets_and_ancillary_data() {
    let pkt = Packet { ll: &[1; 14], net: &[2; 6], from_ll: false, protocol: 0x806, pkttype: 4, ifindex: 77, hatype: 1, cpu: 3, random: 9 };
    let ld = |k: i32| { let p = [i(0x30, 0, 0, k as u32), RET_A]; assert!(check(&p)); run(&p, &pkt) };
    assert_eq!((ld(0), ld(5), ld(6)), (2, 2, 0));
    assert_eq!((ld(-0x100000), ld(-0x200000), ld(-0x200000 + 14)), (2, 1, 2));
    assert_eq!((ld(-0x1000), ld(-0x1000 + 4), ld(-0x1000 + 8), ld(-0x1000 + 28)), (0x806, 4, 77, 1));
    assert_eq!((ld(-0x1000 + 44), ld(-0x1000 + 48)), (0, 0));
    let len = [i(0x80, 0, 0, 0), RET_A];
    assert_eq!(run(&len, &pkt), 6);
    assert_eq!(run(&len, &Packet { from_ll: true, ..pkt }), 20);
}

#[test]
fn arithmetic() {
    // (code, a, operand, result) with the operand as a constant and in X.
    for (c, a, v, r) in [(0x04, u32::MAX, 2, 1), (0x14, 1, 2, u32::MAX), (0x24, 1 << 31, 2, 0), (0x34, 7, 2, 3), (0x44, 5, 2, 7), (0x54, 7, 5, 5),
                         (0x64, 1, 31, 1 << 31), (0x74, 1 << 31, 31, 1), (0x94, 7, 4, 3), (0xa4, 6, 3, 5)] {
        let k = [i(0, 0, 0, a), i(c, 0, 0, v), RET_A];
        let x = [i(0, 0, 0, a), i(1, 0, 0, v), i(c | 8, 0, 0, 0), RET_A];
        for p in [&k[..], &x[..]] { assert!(check(p)); assert_eq!(run(p, &Packet::default()), r, "{c:#x}"); }
    }
    // By 0 in X: the packet is dropped.
    for c in [0x3c, 0x9c] { assert_eq!(run(&[i(0, 0, 0, 5), i(c, 0, 0, 0), RET_A], &Packet::default()), 0); }
    assert_eq!(run(&[i(0, 0, 0, 5), i(0x84, 0, 0, 0), RET_A], &Packet::default()), 5u32.wrapping_neg());
}

#[test]
fn what_check_refuses() {
    let ret = i(6, 0, 0, 0);
    let bad: &[&[Insn]] = &[
        &[], &[i(0, 0, 0, 0)],                       // empty; no return at the end
        &[i(0x34, 0, 0, 0), ret], &[i(0x94, 0, 0, 0), ret], // division by 0
        &[i(0x64, 0, 0, 32), ret],                   // shift
        &[i(0x02, 0, 0, 16), ret],                   // memory word
        &[i(0x05, 0, 0, 1), ret], &[i(0x15, 1, 0, 0), ret], &[i(0x15, 0, 1, 0), ret], // jumps out
        &[i(0x05, 0, 0, u32::MAX), ret],
        &[i(0x20, 0, 0, -0x1000i32 as u32 + 64), ret], &[i(0x20, 0, 0, -0x1000i32 as u32 + 1), ret], // ancillary data
        &[i(0x60, 0, 0, 3), ret],                    // word never written
        &[i(0x15, 0, 1, 0), i(0x02, 0, 0, 3), i(0x60, 0, 0, 3), ret], // written on one path only
        &[i(0x8c, 0, 0, 0), ret], &[i(0x0d, 0, 0, 0), ret], &[i(0x18, 0, 0, 0), ret], &[i(0x0e, 0, 0, 0), ret], &[i(0x106, 0, 0, 0), ret],
    ];
    for p in bad { assert!(!check(p), "{p:?}"); }
    assert!(check(&[i(0x15, 1, 0, 0), i(0x02, 0, 0, 3), i(0x02, 0, 0, 3), i(0x60, 0, 0, 3), ret]));
    assert!(check(&[i(0x02, 0, 0, 3), i(0x15, 0, 0, 0), i(0x60, 0, 0, 3), ret]));
    assert!(check(&vec![ret; 4096]) && !check(&vec![ret; 4097]));
}

/// Whatever `check` lets through ends and doesn't panic.
#[test]
fn random_programs() {
    let mut s = 0x9e3779b97f4a7c15u64;
    let mut rnd = move || { s ^= s << 13; s ^= s >> 7; s ^= s << 17; s };
    let codes = [0x20, 0x28, 0x30, 0x40, 0x48, 0x50, 0, 0x60, 0x80, 1, 0x61, 0x81, 0xb1, 2, 3, 4, 0xc, 0x14, 0x24, 0x34, 0x3c, 0x54, 0x64, 0x6c, 0x7c, 0x84, 0x9c, 0xa4,
                 5, 0x15, 0x1d, 0x25, 0x35, 0x45, 6, 0x16, 7, 0x87];
    let ll = [0x5a; 14];
    let net: Vec<u8> = (0..64).collect();
    let mut accepted = 0;
    for _ in 0..200_000 {
        let n = 1 + rnd() as usize % 12;
        let mut p: Vec<Insn> = (0..n).map(|_| {
            let r = rnd();
            let k = match r >> 32 & 7 { 0 => rnd() as u32, 1 => (-0x1000i32 as u32).wrapping_add(rnd() as u32 & 63), 2 => (-0x100000i32 as u32).wrapping_add(rnd() as u32 & 127), _ => rnd() as u32 & 15 };
            i(codes[r as usize % codes.len()], (r >> 16 & 3) as u8, (r >> 20 & 3) as u8, k)
        }).collect();
        p.push(RET_A);
        if check(&p) {
            accepted += 1;
            for from_ll in [false, true] { run(&p, &Packet { ll: &ll, net: &net, from_ll, ..Default::default() }); }
        }
    }
    assert!(accepted > 1000);
}
